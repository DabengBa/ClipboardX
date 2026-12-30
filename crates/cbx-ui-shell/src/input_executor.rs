//! Carries out [`cbx_shell_fsm::InputSession`] effects. The session alone decides who owns
//! keyboard input; this module performs its effects on the platform and the panel view, and
//! feeds platform facts (window shown, own-window focus, captured keys) back into it.

use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::Arc;

use cbx_domain::{ForegroundWindowToken, HotkeyKeyDecision, PassivePanelKeyEvent, ShortcutAction};
use cbx_ipc::host::PasteHandoff;
use cbx_shell_fsm::{
    FocusInput, InputEffect, InputEvent, InputPhase, KeyStroke, PanelFocusMode, PasteKind,
    SessionId, SummonKind, resolve_visible_panel_topmost,
};
use cbx_ui_history::HistoryPanel;
use cbx_ui_primitives::{handle_hotkey_key_down, take_active_input_promotion_request};
use gpui_kit::{App, Context, Window};

use crate::effect_executor::{
    MainWindowPlacement, MainWindowShowAction, schedule_main_window_placement,
    sync_passive_overlay_for_summon,
};
use crate::{ShellAction, ShellController};

/// What the input session decided for a paste hand-off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PasteDecision {
    Paste {
        session: SessionId,
        target: Option<ForegroundWindowToken>,
    },
    Abort,
}

impl ShellController {
    /// Focus mode the window chrome and dismissal policies apply right now.
    pub(crate) fn panel_focus_mode(&self) -> PanelFocusMode {
        self.input.panel_focus_mode()
    }

    /// External window the passive panel was summoned over, while the panel stays passive.
    pub(crate) fn passive_anchor_target(&self) -> Option<ForegroundWindowToken> {
        if self.panel_focus_mode() == PanelFocusMode::PassiveOverlay {
            self.input.anchor()
        } else {
            None
        }
    }

    /// Starts a new input session for a panel summon anchored on the current foreground window.
    pub(crate) fn summon_input(&mut self, kind: SummonKind, cx: &mut App) {
        let anchor = self.ports.capture().current_foreground_target();
        self.run_input(InputEvent::Summon { kind, anchor }, cx);
    }

    /// Steps the session with `event` and runs the resulting effects in order; facts produced
    /// while running effects are fed back after the current batch.
    pub(crate) fn run_input(&mut self, event: InputEvent, cx: &mut App) {
        let mut pending = VecDeque::from([event]);
        while let Some(next) = pending.pop_front() {
            let effects = self.input.step(next);
            if self.input.has_ime_composition() {
                // A chord queued before preedit cannot become valid again on commit.
                self.queue_release = None;
            }
            self.view_session.set(self.input.current_session());
            for effect in effects {
                if let Some(fact) = self.run_input_effect(effect, cx) {
                    pending.push_back(fact);
                }
            }
        }
        self.ports
            .paste()
            .publish_input_session(self.input.current_session());
    }

    /// Hands the selected entry over to the external target after a paste request: focus goes
    /// back to the target first, the panel hides (or stays pinned), then the queued paste runs
    /// if the session confirmed it.
    pub(crate) fn hand_off_paste(
        &mut self,
        handoff: PasteHandoff,
        keep_visible: bool,
        cx: &mut App,
    ) {
        self.paste_decision = None;
        // A copy-only completion can outlive the panel. A real paste without
        // a panel session is allowed only before the first tracked summon.
        let standalone = self.input.phase() == InputPhase::Dormant
            && (handoff.request.is_none() || self.input.current_session() == 0);
        if !standalone && !self.input.admits_panel_paste() {
            self.ports.paste().discard_pending_auto_paste(handoff);
            return;
        }
        self.close_hover_preview(cx);
        if standalone {
            let target = handoff.target;
            if handoff.request.is_some() {
                self.ports.paste().restore_foreground_target_now(target);
            } else {
                self.ports.paste().restore_foreground_now();
            }
            self.paste_decision = Some(PasteDecision::Paste {
                session: self.input.current_session(),
                target,
            });
        } else {
            self.run_input(
                InputEvent::Paste {
                    kind: PasteKind::Regular,
                    keep_visible,
                },
                cx,
            );
            if self.paste_decision.is_none() {
                self.ports.paste().discard_pending_auto_paste(handoff);
                return;
            }
        }
        if keep_visible {
            self.enter_pinned_bystander(cx);
        } else {
            self.dismiss_panel_explicitly(420, cx);
        }
        match self.paste_decision.take() {
            Some(PasteDecision::Paste { session, target })
                if session == handoff.session && handoff.request.is_some() =>
            {
                self.ports
                    .paste()
                    .dispatch_pending_auto_paste(handoff, target);
            }
            _ => self.ports.paste().discard_pending_auto_paste(handoff),
        }
    }

    /// The main window is on screen for `session`: ignore stale presentations from older
    /// summons; otherwise bind passive capture and deliver pre-show keys.
    pub(crate) fn on_main_window_shown(&mut self, session: SessionId, cx: &mut App) {
        if !self.input.admits(session) {
            return;
        }
        if self.input.is_capture_armed() && self.passive_epoch != 0 {
            self.ports
                .platform
                .input
                .commit_passive_overlay_visible(self.passive_epoch, self.main_native_handle);
        }
        self.run_input(InputEvent::Shown { session }, cx);
        if matches!(self.input.phase(), InputPhase::Activating { .. })
            && self.is_panel_foreground_eligible(self.current_panel_active(cx))
        {
            self.awaiting_initial_focus = false;
            self.run_input(
                InputEvent::OwnFocus {
                    session,
                    gained: true,
                },
                cx,
            );
        }
    }

    fn is_panel_foreground_eligible(&self, window_active: bool) -> bool {
        self.panel_policy.editor_focus(window_active, false, || {
            self.ports.platform.window_focus.is_own_process_foreground()
        }) == cbx_shell_fsm::EditorFocus::Confirmed
    }

    fn drain_for_session(&mut self, session: SessionId, cx: &mut App) -> bool {
        if !self.input.admits(session) || !self.input.is_visible() {
            return false;
        }
        self.drain_passive_overlay_keys(cx);
        self.input.admits(session) && self.input.is_visible()
    }

    /// The main window was activated or deactivated. Activation counts as focus only once the
    /// OS also puts this process in front on strict foreground platforms.
    pub(crate) fn on_own_focus_changed(
        &mut self,
        session: SessionId,
        activated: bool,
        cx: &mut App,
    ) {
        // Keys the hook captured before focus arrived must reach the session before focus
        // disarms capture, or the platform drops them with its queue.
        if !self.drain_for_session(session, cx) {
            return;
        }
        let gained = self.is_panel_foreground_eligible(activated);
        if gained {
            self.awaiting_initial_focus = false;
        }
        self.run_input(InputEvent::OwnFocus { session, gained }, cx);
    }

    /// The activation request ran: report focus or a refused activation to the session.
    pub(crate) fn on_activation_settled(&mut self, session: SessionId, cx: &mut App) {
        if self.drain_for_session(session, cx) {
            self.probe_activation(session, cx);
        }
    }

    fn probe_activation(&mut self, session: SessionId, cx: &mut App) {
        if !self.input.admits(session)
            || !matches!(self.input.phase(), InputPhase::Activating { .. })
        {
            return;
        }
        let active = self.current_panel_active(cx);
        let event =
            match self
                .panel_policy
                .editor_focus(active, self.input.awaiting_editor_focus(), || {
                    self.ports.platform.window_focus.is_own_process_foreground()
                }) {
                cbx_shell_fsm::EditorFocus::Confirmed => InputEvent::OwnFocus {
                    session,
                    gained: true,
                },
                cbx_shell_fsm::EditorFocus::Refused => InputEvent::ActivationFailed { session },
                cbx_shell_fsm::EditorFocus::AwaitToolkit => {
                    self.deferred_editor_probe = Some(session);
                    return;
                }
            };
        self.run_input(event, cx);
    }

    fn current_panel_active(&self, cx: &mut App) -> bool {
        self.active_window
            .as_ref()
            .and_then(|(handle, _)| {
                handle
                    .update(cx, |_, window, _| window.is_window_active())
                    .ok()
            })
            .unwrap_or(false)
    }

    /// Schedules placement and show of the main window and reports back stamped with the active
    /// summon session id so a late presentation callback from a hidden session never advances a
    /// newer summon.
    pub(crate) fn schedule_presentation(
        &self,
        placement: Option<MainWindowPlacement>,
        action: Option<MainWindowShowAction>,
        cx: &mut App,
    ) {
        let session = self.input.current_session();
        let tx = self.action_tx.clone();
        let wake = Rc::clone(&self.wake_drain);
        schedule_main_window_placement(
            &self.window_bounds_gen,
            &self.window_focus_gen,
            placement,
            action,
            Some(Box::new(move |_| {
                if tx.send(ShellAction::WindowShown(session)).is_ok() {
                    wake();
                }
            })),
            cx,
        );
    }

    /// Feeds keys captured by the passive hook into the session, after the platform-level
    /// filters: the summon chord's own auto-repeat and Esc closing an open context menu.
    pub(crate) fn drain_passive_overlay_keys(&mut self, cx: &mut App) {
        if take_active_input_promotion_request() {
            self.run_input(InputEvent::Promote, cx);
        }
        while let Some(key) = self.ports.platform.input.poll_passive_overlay_key() {
            let appearing = matches!(self.input.phase(), InputPhase::Summoning { .. });
            if !appearing && (self.main_window_hidden || !self.is_full_panel_visible(cx)) {
                if self.input.is_visible() {
                    self.run_input(InputEvent::Hide, cx);
                } else {
                    self.ports.platform.input.disarm_passive_overlay_capture();
                }
                break;
            }
            if self.context_popup_window.is_some()
                && key == PassivePanelKeyEvent::Action(ShortcutAction::HideOrClearSearch)
            {
                self.close_external_context_menu(cx);
                continue;
            }
            if let PassivePanelKeyEvent::TypeToSearch(ch) = key
                && matches!(
                    handle_hotkey_key_down(&ch.to_string()),
                    HotkeyKeyDecision::SwallowRepeat
                )
            {
                continue;
            }
            let session = self.input.current_session();
            let settled = key == PassivePanelKeyEvent::TextInputSettled;
            self.run_input(InputEvent::PassiveKey { session, key }, cx);
            if settled && self.deferred_editor_probe.take() == Some(session) {
                self.probe_activation(session, cx);
            }
        }
        if take_active_input_promotion_request() {
            self.run_input(InputEvent::Promote, cx);
        }
    }

    fn run_input_effect(&mut self, effect: InputEffect, cx: &mut App) -> Option<InputEvent> {
        let platform = Arc::clone(&self.ports.platform);
        match effect {
            InputEffect::Show { .. } => None,
            InputEffect::Hide { .. } => {
                self.pending_capsule_expand = None;
                None
            }
            InputEffect::ArmPassiveCapture { .. } => {
                self.passive_epoch = sync_passive_overlay_for_summon(&platform, true);
                None
            }
            InputEffect::DisarmPassiveCapture => {
                platform.input.disarm_passive_overlay_capture();
                self.passive_epoch = 0;
                None
            }
            InputEffect::ClickActivation { activates } => {
                platform
                    .window_frame
                    .set_main_window_no_activate_click(!activates);
                None
            }
            InputEffect::RouteToPanel { stroke, .. } => {
                self.deliver_stroke(stroke, cx);
                None
            }
            InputEffect::FocusSearch { .. } => {
                self.with_history_panel(cx, |h, window, cx| h.focus_search_for_typing(window, cx));
                None
            }
            InputEffect::RequestActivation { session } => {
                self.request_panel_activation(session, cx)
            }
            InputEffect::ReleaseFocus { session, target } => {
                if matches!(self.input.phase(), InputPhase::Restoring { .. }) {
                    self.ports
                        .paste()
                        .restore_foreground_target_now(self.input.anchor());
                } else {
                    self.ports.paste().restore_foreground_now();
                }
                // A visible anchor can be only an app hint. Restoring keyboard
                // delivery requires the exact foreground target.
                let confirmed =
                    target.is_some_and(|tok| platform.window_focus.is_foreground_window(tok));
                Some(InputEvent::ForegroundRestored { session, confirmed })
            }
            InputEffect::RequestPaste {
                session, target, ..
            } => {
                self.paste_decision = Some(PasteDecision::Paste { session, target });
                None
            }
            InputEffect::AbortPaste { .. } => {
                self.paste_decision = Some(PasteDecision::Abort);
                None
            }
        }
    }

    fn deliver_stroke(&mut self, stroke: KeyStroke, cx: &mut App) {
        self.ports.control.trigger_mark_interacted();
        match stroke.key {
            PassivePanelKeyEvent::Action(action) => {
                self.with_history_panel(cx, |h, window, cx| {
                    if action == ShortcutAction::HideOrClearSearch
                        && h.handle_escape_cascade(window, cx)
                    {
                        return;
                    }
                    if matches!(
                        action,
                        ShortcutAction::NextFilterTab | ShortcutAction::PrevFilterTab
                    ) && h.is_subform_focused(window, cx)
                    {
                        return;
                    }
                    let search_empty = h.search_query.is_empty();
                    if !search_empty && !h.is_subform_focused(window, cx) {
                        if action == ShortcutAction::BackspaceDelete
                            && h.backspace_search_char_in_place(window, cx)
                        {
                            return;
                        }
                        if action == ShortcutAction::ToggleSpacePreview {
                            h.type_search_char_in_place(' ', window, cx);
                            return;
                        }
                    }
                    // When literal passive typing populated the search box, treat search-yielding
                    // editing shortcuts (such as Delete) as targeting the search query rather than
                    // silently deleting the highlighted clipboard item.
                    let search_focused = !search_empty || h.is_search_focused(window, cx);
                    let _ = h.dispatch_shortcut_action(
                        action,
                        search_focused,
                        search_empty,
                        window,
                        cx,
                    );
                });
            }
            PassivePanelKeyEvent::TypeToSearch(ch) => {
                self.with_history_panel(cx, |h, window, cx| {
                    h.type_search_char_in_place(ch, window, cx);
                });
            }
            // Hand-off progress is consumed by the input session and never routed.
            PassivePanelKeyEvent::TextInputHandoff | PassivePanelKeyEvent::TextInputSettled => {}
        }
    }

    /// Runs `f` on the history panel unless the workspace shows settings.
    fn with_history_panel(
        &self,
        cx: &mut App,
        f: impl FnOnce(&mut HistoryPanel, &mut Window, &mut Context<'_, HistoryPanel>),
    ) {
        let Some((handle, view)) = self.active_window.as_ref().cloned() else {
            return;
        };
        let _ = handle.update(cx, |_, window, cx| {
            view.update(cx, |ws, cx| {
                if !ws.is_on_settings() {
                    ws.update_history(cx, |h, cx| f(h, window, cx));
                }
            });
        });
    }

    /// Activates the panel window; when it already holds focus the confirmation is immediate.
    fn request_panel_activation(&mut self, session: SessionId, cx: &mut App) -> Option<InputEvent> {
        self.ports.control.trigger_mark_interacted();
        self.deferred_editor_probe = None;
        self.awaiting_initial_focus = false;
        self.queue_focus(FocusInput::ActivationRequested);

        let mut is_favorite = false;
        let mut on_settings = false;
        let mut already_active = false;
        if let Some((handle, view)) = self.active_window.as_ref().cloned() {
            let _ = handle.update(cx, |_, window, cx| {
                already_active = window.is_window_active();
                view.update(cx, |ws, cx| {
                    is_favorite = ws.is_window_pinned();
                    on_settings = ws.is_on_settings();
                    ws.hover_expanded_panel = false;
                    ws.is_focused = true;
                    cx.notify();
                });
            });
        }
        let keep_topmost = resolve_visible_panel_topmost(
            on_settings,
            self.ports.shell().has_active_modal_dialog(),
            is_favorite,
        );
        self.last_applied_topmost = Some(keep_topmost);
        let tx = self.action_tx.clone();
        let wake = Rc::clone(&self.wake_drain);
        schedule_main_window_placement(
            &self.window_bounds_gen,
            &self.window_focus_gen,
            None,
            Some(MainWindowShowAction::Activate { keep_topmost }),
            Some(Box::new(move |_| {
                if tx.send(ShellAction::ActivationSettled(session)).is_ok() {
                    wake();
                }
            })),
            cx,
        );
        self.is_panel_foreground_eligible(already_active)
            .then_some(InputEvent::OwnFocus {
                session,
                gained: true,
            })
    }
}
