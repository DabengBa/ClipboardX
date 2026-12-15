//! Primary clipboard history and password-isolated account-vault panel state,
//! drawer transition metrics, spring tab tracking, lifecycle controls, test hooks, and root `Render`.

mod actions;
mod batch_actions;
mod chrome;
pub(crate) mod clean_transform_strip;
pub(crate) mod color_picker;
mod dialogs;
mod drag_paste;
mod hover_guard;
mod lan_drop_modal;
mod list_view;
pub(crate) mod overlays;
pub mod preview;
pub(crate) mod preview_cache;
pub(crate) mod preview_loader;
mod right_pane;
mod shared_ui;
mod tag_editor;
mod topbar_tooltips;
mod undo;

use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use cbx_model::{
    ClipItem, ClipItemId, ClipKind, ClipRowMeta, FilterTab, Group, GroupId, ListItemStyle,
    SmartSubtype, VaultEntryId, VaultRowMeta,
};
use cbx_platform::is_native_drag_active;
use cbx_shell_fsm::{SearchFocusTrigger, should_focus_search_input};
use cbx_ui_primitives::{
    SpringConfig, SpringState, ThemePalette, allows_search_focus, lerp_f32, spx,
    sync_readonly_textarea, ui_font_family,
};
use gpui_kit::component::input::{InputEvent, InputState, TextareaState};
use gpui_kit::prelude::*;
use gpui_kit::{
    App, Context, Entity, FocusHandle, Focusable, ListAlignment, ListState, MouseButton,
    MouseMoveEvent, MouseUpEvent, Pixels, Point, Render, Subscription, Task, Window, canvas, div,
    px,
};
use zeroize::Zeroizing;

use crate::focus_driver::{focus_raw_handle, focus_text_input};
use crate::history::chrome::PanelChromeCtx;
use crate::history::color_picker::ColorPickerOverlayState;
use crate::history::drag_paste::MultiSelection;
use crate::history::hover_guard::PointerDeadzoneGuard;
use crate::history::lan_drop_modal::LanDropModalState;
use crate::history::preview::{PreparedPreview, clamp_textarea_preview_text};
use crate::history::preview_cache::{BoundedPreviewCache, search_placeholder_for_tab};
use crate::history::right_pane::estimate_preview_image_viewport;
use crate::history::undo::DeletedClipUndoStack;
use crate::image_registry::CachedGpuImage;
use crate::platform_bridge::window_shadow_margin;
use crate::runtime::AppRuntime;
use crate::vault::VaultUiState;
pub use crate::view_types::{HoverPreviewRequest, HoverPreviewTarget, PanelRequest};

pub(crate) use self::overlays::ContextMenuAction;

pub(super) const WARM_THUMB_BATCH: usize = 2;
pub(super) const SLIM_LIST_TOP_LOGICAL_Y: f32 = 76.0;
pub(super) const INITIAL_FETCH_LIMIT: usize = 120;
pub(super) const MAX_FETCH_LIMIT: usize = 10_000;
pub(super) const SEARCH_DEBOUNCE_MS: u64 = 60;

/// Spring parameters (`k = 420, d = 34`) driving the 8-tab active pill indicator.
pub(super) const FILTER_TAB_SPRING_CONFIG: SpringConfig = SpringConfig {
    stiffness: 420.0,
    damping: 34.0,
    rest_position_eps: 0.001,
    rest_velocity_eps: 0.005,
};

/// Resolved preview payload rendered inside the external slim-mode hover popup window.
#[derive(Clone)]
pub enum HoverPreviewContent {
    Clip {
        item: Rc<ClipItem>,
        prepared: Rc<PreparedPreview>,
        image: Option<CachedGpuImage>,
        image_orig_dims: (u32, u32),
    },
    Vault(Rc<VaultRowMeta>),
}

#[derive(Debug, Clone)]
pub(super) enum RowEntry {
    Clip(Box<ClipRowMeta>),
    Vault(VaultRowMeta),
}

#[derive(Debug, Clone, Copy)]
pub(super) struct RowIconDragState {
    pub(super) item_id: ClipItemId,
    pub(super) source_row_index: usize,
    pub(super) is_top_pinned: bool,
    pub(super) start_pos: Point<Pixels>,
    pub(super) active: bool,
    pub(super) target_pinned_index: Option<usize>,
}

/// RAII re-entrancy guard ensuring at most one modal OS native drag loop is active at a time.
pub(super) struct NativeDragFlightGuard(Arc<AtomicBool>);

impl NativeDragFlightGuard {
    pub(super) fn try_acquire(flag: &Arc<AtomicBool>) -> Option<Self> {
        flag.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Self(Arc::clone(flag)))
    }
}

impl Drop for NativeDragFlightGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

#[derive(Debug, Clone)]
pub(super) struct ToastBanner {
    pub(super) message: String,
    pub(super) shown_at: Instant,
    pub(super) undoable: bool,
}

/// Computes the next `(active_index, pointer_hovered_index)` on row hover enter/leave:
/// - Hovering into a row updates both `active_index` and `pointer_hovered_index`.
/// - Leaving a row clears only `pointer_hovered_index` (when it matches `idx`) while keeping
///   `active_index` pinned on the last hovered row so the single selection highlight stays put.
pub(crate) fn next_hover_state(
    active_index: Option<usize>,
    pointer_hovered_index: Option<usize>,
    idx: usize,
    entered: bool,
) -> (Option<usize>, Option<usize>) {
    if entered {
        (Some(idx), Some(idx))
    } else if pointer_hovered_index == Some(idx) {
        (active_index, None)
    } else {
        (active_index, pointer_hovered_index)
    }
}

/// Continuous visual interpolation state while morphing between slim (`open = 0.0`)
/// and dual-pane (`open = 1.0`) layouts inside the floating shell.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DrawerTransitionVisual {
    /// Eased openness factor in `[0.0, 1.0]`: `0.0` matches slim pixel-for-pixel,
    /// `1.0` matches dual-pane pixel-for-pixel.
    pub open: f32,
    /// Current outer shell logical width for this animation frame.
    pub current_w: f32,
    /// Slim baseline logical width (`open = 0.0`).
    pub slim_w: f32,
    /// Dual-pane target logical width (`open = 1.0`).
    pub dual_w: f32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct DrawerLayoutMetrics {
    pad_top: f32,
    pad_bottom: f32,
    body_px: f32,
    outer_gap: f32,
    body_gap: f32,
    left_w: f32,
    right_viewport_w: f32,
    target_right_w: f32,
    right_opacity: f32,
    right_slide_x: f32,
    extra_chrome_opacity: f32,
    show_right_drawer: bool,
}

fn compute_drawer_layout(
    dt: DrawerTransitionVisual,
    left_list_width: f32,
    ui_scale: f32,
) -> DrawerLayoutMetrics {
    let open = dt.open.clamp(0.0, 1.0);
    let pad = spx(ui_scale, 10.0);
    let dual_col_gap = spx(ui_scale, 10.0);

    let pad_top = pad;
    let pad_bottom = pad;
    let body_px = pad;
    let outer_gap = spx(ui_scale, 7.0);
    let body_gap = lerp_f32(0.0, dual_col_gap, open);

    let slim_inner_w = (dt.slim_w - pad * 2.0).max(120.0);
    let avail_w = (dt.current_w - body_px * 2.0).max(120.0);
    let left_w = lerp_f32(slim_inner_w, left_list_width, open).min(avail_w);
    let right_viewport_w = (avail_w - left_w - body_gap).max(0.0);
    let target_right_w = (dt.dual_w - pad * 2.0 - left_list_width - dual_col_gap).max(160.0);
    let right_opacity = ((open - 0.10) / 0.72).clamp(0.0, 1.0);
    let right_slide_x = 0.0;
    let extra_chrome_opacity = ((open - 0.25) / 0.65).clamp(0.0, 1.0);
    let show_right_drawer = open > 0.005 && right_viewport_w > 1.0;

    DrawerLayoutMetrics {
        pad_top,
        pad_bottom,
        body_px,
        outer_gap,
        body_gap,
        left_w,
        right_viewport_w,
        target_right_w,
        right_opacity,
        right_slide_x,
        extra_chrome_opacity,
        show_right_drawer,
    }
}

pub(super) fn filter_tab_index(tab: FilterTab) -> usize {
    FilterTab::ALL_FULL
        .iter()
        .position(|&candidate| candidate == tab)
        .unwrap_or(0)
}

/// Primary clipboard and account-vault panel rendering both the dual-pane layout
/// and the slim single-column mode with VSync-driven collapse animation,
/// unified hover-sticky highlight, spring-animated 8-tab track, instant image preview,
/// multi-select batch actions, in-memory delete undo, and zero-border context menus.
pub struct HistoryPanel {
    pub(super) runtime: Rc<AppRuntime>,
    pub(super) on_request: Rc<dyn Fn(PanelRequest)>,
    pub(super) focus_handle: FocusHandle,
    pub(super) search_input: Entity<InputState>,
    pub(super) alias_input: Entity<InputState>,
    pub(super) alias_editing_id: Option<ClipItemId>,
    pub(super) group_input: Entity<InputState>,
    pub(super) group_editing_id: Option<ClipItemId>,
    pub(super) tag_input: Entity<InputState>,
    pub(super) content_input: Entity<TextareaState>,
    pub(super) content_editing_id: Option<ClipItemId>,
    pub(super) preview_textarea: Entity<TextareaState>,
    pub(super) last_synced_preview_sig: Option<(ClipItemId, usize, usize)>,
    pub(super) color_picker: Option<ColorPickerOverlayState>,
    pub(super) lan_drop: Option<LanDropModalState>,
    pub(super) group_popover_open: bool,
    pub(super) confirm_clear_open: bool,
    pub(super) batch_manage_mode: bool,
    pub(super) batch_group_modal_open: bool,
    pub(super) scoped_clear_ids: Option<Vec<ClipItemId>>,
    pub(super) image_actual_size: bool,
    pub(super) image_zoom_factor: f32,
    pub(super) image_pan: (f32, f32),
    pub(super) image_pan_drag: Option<(Point<Pixels>, (f32, f32))>,
    pub(super) vault_ui: VaultUiState,
    _subscriptions: Vec<Subscription>,
    pub(super) list_state: ListState,

    pub(super) palette: ThemePalette,
    pub(super) is_slim: bool,
    pub(super) drawer_transition: Option<DrawerTransitionVisual>,
    pub(super) window_pinned: bool,
    pub(super) brand_pin_hovered: bool,

    pub(super) active_tab: FilterTab,
    pub(super) last_search_placeholder_is_accounts: Option<bool>,
    pub(super) tab_spring: SpringState,
    pub(super) tab_spring_last_tick: Option<Instant>,
    pub(super) tab_anim_scheduled: bool,
    pub(super) active_group: Option<GroupId>,
    pub(super) groups: Vec<Group>,
    pub(super) search_query: String,
    pub(super) pending_search_query: Option<String>,
    pub(super) search_debounce_task: Option<Task<()>>,
    pub(super) fetch_limit: usize,
    pub(super) rows: Rc<[RowEntry]>,
    pub(super) total_count: u64,
    pub(super) active_index: Option<usize>,
    pub(super) pointer_hovered_index: Option<usize>,
    pub(super) hover_deadzone: PointerDeadzoneGuard,
    pub(super) pressed_clip_id: Option<ClipItemId>,
    pub(super) multi_selection: MultiSelection,
    pub(super) undo_stack: DeletedClipUndoStack,
    pub(super) row_icon_drag: Option<RowIconDragState>,
    pub(super) native_drag_in_flight: Arc<AtomicBool>,
    pub(super) revealed_sensitive_id: Option<ClipItemId>,
    pub(super) external_context_anchor_row: Option<usize>,
    pub(super) selected_item: Option<ClipItem>,
    pub(super) prepared_preview: Option<PreparedPreview>,
    pub(super) item_cache: BoundedPreviewCache,
    pub(super) selected_vault: Option<VaultRowMeta>,
    pub(super) revealed_vault_secret: Option<(VaultEntryId, Zeroizing<String>)>,
    pub(super) vault_initialized: bool,
    pub(super) vault_has_passphrase: bool,
    pub(super) cached_image: Option<(ClipItemId, CachedGpuImage)>,
    pub(super) cached_image_edge: u32,
    pub(super) cached_image_full_res: bool,
    pub(super) last_panel_height: f32,
    pub(super) last_preview_viewport: (f32, f32),
    pub(super) copied_feedback: Option<(String, Instant)>,
    pub(super) copied_clear_task: Option<Task<()>>,
    pub(super) toast_banner: Option<ToastBanner>,
    pub(super) toast_clear_task: Option<Task<()>>,
    pub(super) vault_delete_confirm_task: Option<Task<()>>,
    pub(super) deferred_allocator_trim_task: Option<Task<()>>,
}

impl Focusable for HistoryPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl HistoryPanel {
    /// Constructs a new panel bound to shared runtime state and window controls.
    pub fn new(
        runtime: Rc<AppRuntime>,
        on_request: Rc<dyn Fn(PanelRequest)>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let cfg = runtime.snapshot_config();
        let palette = ThemePalette::resolve_for_config(&cfg, window.appearance());

        let is_slim = cfg.is_compact_mode;

        let focus_handle = cx.focus_handle();
        let search_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::t!("search.placeholder_slim").to_string())
        });
        let alias_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::t!("preview.alias_placeholder").to_string())
        });
        let group_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::t!("groups.create_placeholder").to_string())
        });
        let tag_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::t!("tags.input_placeholder").to_string())
        });
        let content_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .soft_wrap(true)
                .placeholder(crate::t!("editor.placeholder").to_string())
        });
        let preview_textarea = cx.new(|cx| TextareaState::new(window, cx).soft_wrap(true));

        let vault_ui = VaultUiState::new(
            window,
            cx,
            |panel, window, cx| {
                panel.submit_vault_unlock_passphrase(window, cx);
            },
            |panel, window, cx| {
                panel.save_vault_editor(window, cx);
            },
        );

        let search_sub = cx.subscribe_in(&search_input, window, |this, state, ev, _window, cx| {
            if matches!(ev, InputEvent::Change) {
                let text = state.read(cx).value().to_string();
                this.schedule_search_query(text, cx);
            }
        });

        let alias_sub = cx.subscribe_in(&alias_input, window, |this, state, ev, window, cx| {
            if matches!(ev, InputEvent::PressEnter { .. }) && !state.read(cx).is_composing() {
                this.commit_alias_edit(window, cx);
            }
        });

        let group_sub = cx.subscribe_in(&group_input, window, |this, state, ev, window, cx| {
            if matches!(ev, InputEvent::PressEnter { .. }) && !state.read(cx).is_composing() {
                this.commit_group_create(window, cx);
            }
        });

        let tag_sub = cx.subscribe_in(&tag_input, window, |this, state, ev, window, cx| {
            if matches!(ev, InputEvent::PressEnter { .. }) && !state.read(cx).is_composing() {
                this.commit_tag_input_add(window, cx);
            }
        });

        focus_raw_handle(&focus_handle, window, cx);

        let initial_stride = cfg.scaled_list_row_stride_for(
            if is_slim {
                cbx_model::LayoutSpec::LIST_ROW_SLIM_HEIGHT
            } else {
                cbx_model::LayoutSpec::LIST_ROW_HEIGHT
            },
            2.0,
        );

        let mut panel = Self {
            runtime,
            on_request,
            focus_handle,
            search_input,
            alias_input,
            alias_editing_id: None,
            group_input,
            group_editing_id: None,
            tag_input,
            content_input,
            content_editing_id: None,
            preview_textarea,
            last_synced_preview_sig: None,
            color_picker: None,
            lan_drop: None,
            group_popover_open: false,
            confirm_clear_open: false,
            batch_manage_mode: false,
            batch_group_modal_open: false,
            scoped_clear_ids: None,
            image_actual_size: false,
            image_zoom_factor: 1.0,
            image_pan: (0.0, 0.0),
            image_pan_drag: None,
            vault_ui,
            _subscriptions: vec![search_sub, alias_sub, group_sub, tag_sub],
            list_state: ListState::new(0, ListAlignment::Top, px(240.0))
                .with_uniform_item_height(px(initial_stride)),
            palette,
            is_slim,
            drawer_transition: None,
            window_pinned: false,
            brand_pin_hovered: false,
            active_tab: FilterTab::All,
            last_search_placeholder_is_accounts: Some(false),
            tab_spring: SpringState::new(0.0, 0.0, FILTER_TAB_SPRING_CONFIG),
            tab_spring_last_tick: None,
            tab_anim_scheduled: false,
            active_group: None,
            groups: Vec::new(),
            search_query: String::new(),
            pending_search_query: None,
            search_debounce_task: None,
            fetch_limit: INITIAL_FETCH_LIMIT,
            rows: Rc::from([]),
            total_count: 0,
            active_index: None,
            pointer_hovered_index: None,
            hover_deadzone: PointerDeadzoneGuard::new(),
            pressed_clip_id: None,
            multi_selection: MultiSelection::new(),
            undo_stack: DeletedClipUndoStack::new(),
            row_icon_drag: None,
            native_drag_in_flight: Arc::new(AtomicBool::new(false)),
            revealed_sensitive_id: None,
            external_context_anchor_row: None,
            selected_item: None,
            prepared_preview: None,
            item_cache: BoundedPreviewCache::new(),
            selected_vault: None,
            revealed_vault_secret: None,
            vault_initialized: false,
            vault_has_passphrase: false,
            cached_image: None,
            cached_image_edge: 0,
            cached_image_full_res: false,
            last_panel_height: cfg.effective_window_height(),
            last_preview_viewport: estimate_preview_image_viewport(
                (cfg.effective_dual_width() - cfg.scaled_left_list_width() - 30.0).max(160.0),
                cfg.effective_window_height(),
                cfg.ui_scale_factor(),
            ),
            copied_feedback: None,
            copied_clear_task: None,
            toast_banner: None,
            toast_clear_task: None,
            vault_delete_confirm_task: None,
            deferred_allocator_trim_task: None,
        };
        actions::ensure_history_panel_key_bindings(cx);
        panel.refresh_items(cx);
        panel
    }

    pub fn is_slim(&self) -> bool {
        self.is_slim
    }

    /// Updates continuous slim <-> dual drawer transition visuals during the shell morph animation.
    pub fn set_drawer_transition(
        &mut self,
        transition: Option<DrawerTransitionVisual>,
        cx: &mut Context<'_, Self>,
    ) {
        self.drawer_transition = transition;
        cx.notify();
    }

    pub fn is_window_pinned(&self) -> bool {
        self.window_pinned
    }

    /// Syncs the shell's pin-window (always-on-top / disable blur-hide) indicator into the top bar.
    pub fn set_window_pinned(&mut self, pinned: bool, cx: &mut Context<'_, Self>) {
        let reset_hover = !pinned && self.brand_pin_hovered;
        if self.window_pinned != pinned || reset_hover {
            self.window_pinned = pinned;
            if !pinned {
                self.brand_pin_hovered = false;
            }
            cx.notify();
        }
    }

    /// Toggles the temporary window-pin state from the top-left brand slot and notifies the shell.
    pub(super) fn toggle_brand_window_pin(&mut self, cx: &mut Context<'_, Self>) {
        self.window_pinned = !self.window_pinned;
        if !self.window_pinned {
            self.brand_pin_hovered = false;
        }
        cx.notify();
        (self.on_request)(PanelRequest::ToggleWindowPin);
    }

    /// Requests hiding the main panel while resetting any temporary window pin back to the brand icon.
    pub(super) fn request_hide_window(&mut self, cx: &mut Context<'_, Self>) {
        if self.window_pinned || self.brand_pin_hovered {
            self.window_pinned = false;
            self.brand_pin_hovered = false;
            cx.notify();
        }
        (self.on_request)(PanelRequest::HideWindow);
    }

    /// Returns `true` while an inline form or context popover is open and blur-auto-hide must pause.
    pub fn is_editing_inline(&self) -> bool {
        self.is_editing_inline_form()
            || self.group_popover_open
            || self.confirm_clear_open
            || self.batch_group_modal_open
            || self.is_color_picker_open()
            || self.is_lan_drop_open()
    }

    /// Returns `true` while the user is dragging a clip row (pin reorder or OS native drag-out).
    pub fn is_dragging_clip(&self) -> bool {
        self.row_icon_drag.is_some()
            || self.native_drag_in_flight.load(Ordering::Acquire)
            || is_native_drag_active()
    }

    /// Returns `true` when focus loss should be ignored (temporarily pinned window, editing form,
    /// active IME composition, active clip drag, or OS modal file dialog).
    pub fn is_blur_exempt(&self, cx: &App) -> bool {
        self.window_pinned
            || self.is_editing_inline_form()
            || self.confirm_clear_open
            || self.batch_group_modal_open
            || self.is_color_picker_open()
            || self.has_active_ime_composition(cx)
            || self.is_dragging_clip()
            || self.runtime.has_active_modal_dialog()
    }

    /// Closes transient overlay popovers, clears multi-selection when the panel is unpinned, and
    /// zeroizes any revealed vault secret when the panel loses focus or hides.
    pub fn dismiss_transient_popovers(&mut self, cx: &mut Context<'_, Self>) -> bool {
        let clear_batch = !self.window_pinned;
        let stopped_lan_drop = self.stop_lan_drop_server();
        let had = stopped_lan_drop
            || self.group_popover_open
            || self.confirm_clear_open
            || (clear_batch && (self.batch_manage_mode || !self.multi_selection.is_empty()))
            || self.batch_group_modal_open
            || self.color_picker.is_some()
            || self.revealed_vault_secret.is_some();
        self.group_popover_open = false;
        self.confirm_clear_open = false;
        self.scoped_clear_ids = None;
        if clear_batch {
            self.batch_manage_mode = false;
            self.multi_selection.clear();
        }
        self.batch_group_modal_open = false;
        self.color_picker = None;
        self.external_context_anchor_row = None;
        self.revealed_vault_secret = None;
        self.vault_ui.reveal_password = false;
        if had {
            cx.notify();
        }
        had
    }

    /// Returns `true` only for active inline text/vault editing forms (not transient dropdowns).
    pub fn is_editing_inline_form(&self) -> bool {
        self.alias_editing_id.is_some()
            || self.group_editing_id.is_some()
            || self.content_editing_id.is_some()
            || self.vault_ui.editor_open
    }

    /// Returns `true` when the top search text input currently owns keyboard focus.
    pub fn is_search_focused(&self, window: &Window, cx: &App) -> bool {
        self.search_input
            .read(cx)
            .focus_handle(cx)
            .is_focused(window)
    }

    /// Transfers keyboard focus according to [`should_focus_search_input`]: focuses the search
    /// input strictly on explicit pointer click or `Ctrl/Cmd+F`, and keeps focus on the panel
    /// root handle for every automatic summon, restore, hotkey release, or submodal dismissal.
    pub fn focus_for_trigger(
        &self,
        trigger: SearchFocusTrigger,
        window: &mut Window,
        cx: &mut App,
    ) {
        if should_focus_search_input(trigger, allows_search_focus()) {
            focus_text_input(&self.search_input, None, window, cx);
        } else {
            focus_raw_handle(&self.focus_handle, window, cx);
        }
    }

    /// Moves keyboard focus to the panel root handle, clearing any active text-input caret.
    pub fn focus_panel_host(&self, window: &mut Window, cx: &mut App) {
        focus_raw_handle(&self.focus_handle, window, cx);
    }

    /// Ensures focus stays on the panel root once the summon hotkey is physically released
    /// without disturbing an active inline subform or an explicitly focused search input.
    pub fn restore_root_focus_if_unlocked(&self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if !self.is_subform_focused(window, cx) && !self.is_search_focused(window, cx) {
            self.focus_for_trigger(SearchFocusTrigger::HotkeyPhysicalRelease, window, cx);
        }
    }

    /// Updates or clears the list row index locked by an open external slim-mode context menu.
    pub fn set_external_context_anchor_row(
        &mut self,
        anchor: Option<usize>,
        cx: &mut Context<'_, Self>,
    ) {
        if self.external_context_anchor_row != anchor {
            self.external_context_anchor_row = anchor;
            cx.notify();
        }
    }

    /// Switches list selection to `target_row` when an external context menu auto-dismisses after
    /// dwelling on a neighboring row, returning the hover preview request for immediate display.
    pub fn apply_external_context_hover_switch(
        &mut self,
        target_row: usize,
        cx: &mut Context<'_, Self>,
    ) -> Option<HoverPreviewRequest> {
        self.external_context_anchor_row = None;
        if target_row >= self.rows.len() {
            cx.notify();
            return None;
        }
        self.active_index = Some(target_row);
        self.pointer_hovered_index = Some(target_row);
        cx.notify();
        self.hover_preview_request_for_index(target_row, false)
    }

    /// Updates the rendered theme palette smoothly during the theme cross-fade.
    pub fn set_animated_palette(&mut self, palette: ThemePalette, cx: &mut Context<'_, Self>) {
        self.palette = palette;
        cx.notify();
    }

    /// Synchronizes the top search-box placeholder with the active tab (`Accounts` vs history tabs),
    /// updating the underlying `InputState` only when the tab category changes or `force` is set.
    fn sync_search_placeholder_for_tab(
        &mut self,
        force: bool,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let is_accounts = self.active_tab == FilterTab::Accounts;
        if !force && self.last_search_placeholder_is_accounts == Some(is_accounts) {
            return;
        }
        self.last_search_placeholder_is_accounts = Some(is_accounts);
        let placeholder = search_placeholder_for_tab(self.active_tab);
        self.search_input
            .update(cx, |s, cx| s.set_placeholder(placeholder, window, cx));
    }

    /// Updates localized input placeholders after settings/locale changes without disrupting theme fades.
    pub fn refresh_locale_placeholders(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.sync_search_placeholder_for_tab(true, window, cx);
        self.alias_input.update(cx, |s, cx| {
            s.set_placeholder(
                crate::t!("preview.alias_placeholder").to_string(),
                window,
                cx,
            )
        });
        self.group_input.update(cx, |s, cx| {
            s.set_placeholder(
                crate::t!("groups.create_placeholder").to_string(),
                window,
                cx,
            )
        });
        self.tag_input.update(cx, |s, cx| {
            s.set_placeholder(crate::t!("tags.input_placeholder").to_string(), window, cx)
        });
        self.content_input.update(cx, |s, cx| {
            s.set_placeholder(crate::t!("editor.placeholder").to_string(), window, cx)
        });
        cx.notify();
    }

    /// Applies the visual slim/dual state driven by the shell's zero-reflow morph animation.
    pub fn apply_slim_mode(
        &mut self,
        target_slim: bool,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.is_slim = target_slim;
        self.external_context_anchor_row = None;
        if target_slim {
            self.batch_manage_mode = false;
            self.batch_group_modal_open = false;
            self.scoped_clear_ids = None;
            self.multi_selection.clear();
        }
        self.runtime.set_compact_mode(target_slim);

        if target_slim && !FilterTab::ALL_SLIM.contains(&self.active_tab) {
            self.active_tab = FilterTab::All;
            let idx = filter_tab_index(self.active_tab) as f32;
            self.tab_spring.position = idx;
            self.tab_spring.target = idx;
            self.tab_spring.velocity = 0.0;
        }
        self.refresh_items_with_scroll(cx, false);
        if !target_slim {
            self.load_preview_entry();
        }
        self.sync_search_placeholder_for_tab(true, window, cx);
        cx.notify();
    }

    /// Requests the shell controller to perform a smooth slim <-> dual drawer toggle.
    pub fn toggle_compact(&mut self, _window: &mut Window, _cx: &mut Context<'_, Self>) {
        (self.on_request)(PanelRequest::HoverPreview(None));
        (self.on_request)(PanelRequest::ToggleCompact);
    }

    pub(super) fn retarget_tab_spring(&mut self, tab: FilterTab) {
        let target_idx = filter_tab_index(tab) as f32;
        if self.runtime.snapshot_config().smooth_collapse_animation {
            self.tab_spring.retarget(target_idx);
            if self.tab_spring_last_tick.is_none() {
                self.tab_spring_last_tick = Some(Instant::now());
            }
        } else {
            self.tab_spring.position = target_idx;
            self.tab_spring.target = target_idx;
            self.tab_spring.velocity = 0.0;
            self.tab_spring_last_tick = None;
        }
    }

    fn step_tab_spring_frame(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.tab_spring.is_settled() {
            self.tab_spring.position = self.tab_spring.target;
            self.tab_spring.velocity = 0.0;
            self.tab_spring_last_tick = None;
            return;
        }
        let now = Instant::now();
        let dt = self.tab_spring_last_tick.map_or(1.0 / 60.0, |prev| {
            now.saturating_duration_since(prev).as_secs_f32()
        });
        self.tab_spring_last_tick = Some(now);
        self.tab_spring.step(dt);
        if self.tab_spring.is_settled() {
            self.tab_spring.position = self.tab_spring.target;
            self.tab_spring.velocity = 0.0;
            self.tab_spring_last_tick = None;
            return;
        }
        if !self.tab_anim_scheduled {
            self.tab_anim_scheduled = true;
            let weak = cx.weak_entity();
            window.on_next_frame(move |_, cx| {
                let _ = weak.update(cx, |this, cx| {
                    this.tab_anim_scheduled = false;
                    cx.notify();
                });
            });
        }
    }

    pub(super) fn current_list_row_stride(&self, cfg: &cbx_model::AppConfig) -> f32 {
        let (base_h, base_gap) = if self.active_tab == FilterTab::Accounts {
            if self.is_slim {
                (cbx_model::LayoutSpec::LIST_ROW_SLIM_ACCOUNT_HEIGHT, 3.0)
            } else {
                (cbx_model::LayoutSpec::LIST_ROW_VAULT_HEIGHT, 3.0)
            }
        } else if self.is_slim {
            (cbx_model::LayoutSpec::LIST_ROW_SLIM_HEIGHT, 2.0)
        } else {
            (cbx_model::LayoutSpec::LIST_ROW_HEIGHT, 2.0)
        };
        cfg.scaled_list_row_stride_for(base_h, base_gap)
    }

    #[cfg(test)]
    pub(crate) fn test_visible_row_count(&self) -> usize {
        self.rows.len()
    }

    #[cfg(test)]
    pub(crate) fn test_active_tab(&self) -> FilterTab {
        self.active_tab
    }

    #[cfg(test)]
    pub(crate) fn test_switch_filter_tab(&mut self, tab: FilterTab, cx: &mut Context<'_, Self>) {
        self.switch_filter_tab(tab, cx);
    }

    #[cfg(test)]
    pub(crate) fn test_set_search_query(&mut self, query: &str, cx: &mut Context<'_, Self>) {
        self.search_query = query.to_owned();
        self.pending_search_query = None;
        self.search_debounce_task = None;
        self.refresh_items(cx);
    }

    #[cfg(test)]
    pub(crate) fn test_first_clip_id(&self) -> Option<ClipItemId> {
        self.rows.iter().find_map(|row| match row {
            RowEntry::Clip(summary) => Some(summary.id),
            RowEntry::Vault(_) => None,
        })
    }

    #[cfg(test)]
    pub(crate) fn test_delete_clip_with_undo(
        &mut self,
        id: ClipItemId,
        cx: &mut Context<'_, Self>,
    ) {
        self.delete_clip_with_undo(id, cx);
    }

    #[cfg(test)]
    pub(crate) fn test_undo_last_delete(&mut self, cx: &mut Context<'_, Self>) {
        self.undo_last_delete(cx);
    }

    #[cfg(test)]
    pub(crate) fn test_has_undo_banner(&self) -> bool {
        self.toast_banner.as_ref().is_some_and(|b| b.undoable)
    }

    #[cfg(test)]
    pub(crate) fn test_selected_vault_is_some(&self) -> bool {
        self.selected_vault.is_some()
    }

    #[cfg(test)]
    pub(crate) fn test_begin_content_edit(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.begin_content_edit(window, cx);
    }

    #[cfg(test)]
    pub(crate) fn test_content_editor_value(&self, cx: &App) -> String {
        self.content_input.read(cx).value().to_string()
    }

    #[cfg(test)]
    pub(crate) fn test_set_content_editor_value(
        &mut self,
        text: &str,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.content_input
            .update(cx, |s, cx| s.set_value(text.to_owned(), window, cx));
    }

    #[cfg(test)]
    pub(crate) fn test_save_content_edit_in_place(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.save_content_edit(false, false, window, cx);
    }

    #[cfg(test)]
    pub(crate) fn test_restore_original_content(
        &mut self,
        id: ClipItemId,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.restore_original_content(id, window, cx);
    }

    #[cfg(test)]
    pub(crate) fn test_select_all_visible_clips(&mut self, cx: &mut Context<'_, Self>) -> usize {
        self.multi_selection.clear();
        if self.is_slim || self.active_tab == FilterTab::Accounts {
            self.batch_manage_mode = false;
            cx.notify();
            return 0;
        }
        self.batch_manage_mode = true;
        for (idx, row) in self.rows.iter().enumerate() {
            if let RowEntry::Clip(summary) = row {
                self.multi_selection.toggle(summary.id, idx);
            }
        }
        cx.notify();
        self.multi_selection.len()
    }

    #[cfg(test)]
    pub(crate) fn test_is_batch_manage_mode(&self) -> bool {
        self.is_dual_batch_mode()
    }

    #[cfg(test)]
    pub(crate) fn test_visible_clip_count(&self) -> usize {
        self.rows
            .iter()
            .filter(|r| matches!(r, RowEntry::Clip(_)))
            .count()
    }

    #[cfg(test)]
    pub(crate) fn test_is_search_focused(&self, window: &Window, cx: &App) -> bool {
        self.is_search_focused(window, cx)
    }

    #[cfg(test)]
    pub(crate) fn test_active_index(&self) -> Option<usize> {
        self.active_index
    }

    #[cfg(test)]
    pub(crate) fn test_external_context_anchor_row(&self) -> Option<usize> {
        self.external_context_anchor_row
    }

    /// Coalesces a deferred OS allocator trim after new image textures enter the render pipeline
    /// so transient pages left by GPUI's background PNG decoder are returned promptly.
    fn schedule_deferred_allocator_trim_if_needed(&mut self, cx: &mut Context<'_, Self>) {
        if !self.runtime.take_deferred_allocator_trim() {
            return;
        }
        let runtime = Rc::clone(&self.runtime);
        self.deferred_allocator_trim_task = Some(cx.spawn(async move |_, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(350))
                .await;
            runtime.platform.system.trim_allocator_caches();
        }));
    }

    #[cfg(test)]
    pub(crate) fn test_first_clip_summary(&self) -> Option<cbx_model::ClipRowMeta> {
        self.rows.iter().find_map(|r| match r {
            RowEntry::Clip(s) => Some((**s).clone()),
            RowEntry::Vault(_) => None,
        })
    }

    #[cfg(test)]
    pub(crate) fn test_toast_message(&self) -> Option<String> {
        self.toast_banner.as_ref().map(|b| b.message.clone())
    }
}

impl Render for HistoryPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        self.runtime.flush_evicted_gpu_images(Some(window), cx);
        self.step_tab_spring_frame(window, cx);
        self.sync_search_placeholder_for_tab(false, window, cx);

        let palette = self.palette.clone();
        let cfg = self.runtime.snapshot_config();
        let ui_scale = cfg.ui_scale_factor();
        let drawer_open = self
            .drawer_transition
            .map_or(if self.is_slim { 0.0 } else { 1.0 }, |dt| {
                dt.open.clamp(0.0, 1.0)
            });
        let is_accounts = self.active_tab == FilterTab::Accounts;
        let left_list_width = if is_accounts {
            cfg.scaled_vault_left_list_width()
        } else {
            cfg.scaled_left_list_width()
        };
        let drawer_layout = self
            .drawer_transition
            .map(|dt| compute_drawer_layout(dt, left_list_width, ui_scale));
        let slim_visual = if self.drawer_transition.is_some() {
            drawer_open < 0.5
        } else {
            self.is_slim
        };

        if !slim_visual
            && !is_accounts
            && self.content_editing_id.is_none()
            && let (Some(item), Some(prep)) = (&self.selected_item, &self.prepared_preview)
            && matches!(item.summary.kind, ClipKind::Text | ClipKind::RichText)
        {
            let text_opt = if cfg.mask_sensitive_preview
                && self.revealed_sensitive_id != Some(item.summary.id)
                && let Some(sens) = prep.semantic.sensitive.as_ref()
            {
                Some(sens.masked_preview.as_str())
            } else {
                match item.summary.subtype {
                    SmartSubtype::Plain => Some(prep.plain_truncated.as_str()),
                    SmartSubtype::Code | SmartSubtype::Json => Some(prep.code_visible.as_str()),
                    _ => None,
                }
            };
            if let Some(text) = text_opt {
                let sig = (item.summary.id, text.as_ptr() as usize, text.len());
                if self.last_synced_preview_sig != Some(sig) {
                    self.last_synced_preview_sig = Some(sig);
                    let bounded = clamp_textarea_preview_text(text);
                    sync_readonly_textarea(&self.preview_textarea, &bounded, window, cx);
                }
            }
        }

        if self.lan_drop.is_some() {
            let _ = self.sync_lan_drop_received(cx);
        }
        self.sync_pending_toast(cx);
        let copied_badge = self.current_copied_label();
        let is_paused = self.runtime.is_paused();
        let vault_unlocked = self.runtime.render_snapshot().vault_unlocked;
        if !vault_unlocked
            && (self.vault_ui.editor_open
                || self.selected_vault.is_some()
                || self.revealed_vault_secret.is_some()
                || self.rows.iter().any(|r| matches!(r, RowEntry::Vault(_))))
        {
            self.selected_vault = None;
            self.revealed_vault_secret = None;
            self.vault_ui.clear_sensitive_editor(window, cx);
            if is_accounts {
                self.rows = Rc::from([]);
                self.total_count = 0;
                self.active_index = None;
            } else {
                let filtered: Vec<RowEntry> = self
                    .rows
                    .iter()
                    .filter(|r| !matches!(r, RowEntry::Vault(_)))
                    .cloned()
                    .collect();
                self.rows = Rc::from(filtered);
                if let Some(idx) = self.active_index
                    && idx >= self.rows.len()
                {
                    self.active_index = self.rows.len().checked_sub(1);
                }
            }
            let stride = self.current_list_row_stride(&cfg);
            self.list_state
                .reset_with_uniform_height(self.rows.len(), px(stride));
            if self.is_slim {
                (self.on_request)(PanelRequest::HoverPreview(None));
            }
        }

        let show_right = drawer_layout.map_or(!self.is_slim, |l| l.show_right_drawer);
        let show_slim_locked_vault = !show_right && slim_visual && is_accounts && !vault_unlocked;

        let pad_top = drawer_layout.map_or(spx(ui_scale, 10.0), |l| l.pad_top);
        let pad_bottom = drawer_layout.map_or(spx(ui_scale, 10.0), |l| l.pad_bottom);
        let body_px = drawer_layout.map_or(spx(ui_scale, 10.0), |l| l.body_px);
        let outer_gap = drawer_layout.map_or(spx(ui_scale, 7.0), |l| l.outer_gap);
        let body_gap = drawer_layout
            .map_or(if show_right { spx(ui_scale, 10.0) } else { 0.0 }, |l| {
                l.body_gap
            });

        let raw_win_w =
            (f32::from(window.viewport_size().width) - window_shadow_margin() * 2.0).round();
        let raw_win_h =
            (f32::from(window.viewport_size().height) - window_shadow_margin() * 2.0).round();
        let effective_win_w = if raw_win_w >= 200.0 {
            raw_win_w
        } else if slim_visual {
            cfg.effective_slim_width()
        } else {
            cfg.effective_dual_width()
        };
        let effective_win_h = if raw_win_h >= 200.0 {
            raw_win_h
        } else {
            cfg.effective_window_height()
        };
        let right_pane_width = if let Some(layout) = drawer_layout {
            layout.target_right_w
        } else if show_right {
            (effective_win_w - body_px * 2.0 - left_list_width - body_gap).max(160.0)
        } else {
            (effective_win_w - body_px * 2.0).max(160.0)
        };
        self.last_panel_height = effective_win_h;
        self.last_preview_viewport =
            estimate_preview_image_viewport(right_pane_width, effective_win_h, ui_scale);
        let desired_img_edge = self.desired_preview_image_edge();

        let count_text = if is_accounts {
            crate::t!("vault.count_entries", count = self.total_count).to_string()
        } else {
            crate::t!("search.count_items", count = self.total_count).to_string()
        };

        if show_right
            && (self.selected_item.is_none()
                || self.selected_item.as_ref().is_some_and(|item| {
                    item.summary.kind == ClipKind::Image
                        && (self
                            .cached_image
                            .as_ref()
                            .is_none_or(|(cid, _)| *cid != item.summary.id)
                            || self.cached_image_needs_bucket_upgrade(desired_img_edge))
                }))
        {
            self.load_preview_entry();
        }
        self.runtime.flush_evicted_gpu_images(Some(window), cx);
        self.schedule_deferred_allocator_trim_if_needed(cx);

        let cached_image = self.selected_item.as_ref().and_then(|item| {
            self.cached_image
                .as_ref()
                .filter(|(cached_id, _)| *cached_id == item.summary.id)
                .map(|(_, img)| img.clone())
        });

        let has_update_badge = self.runtime.update_status().has_actionable_update();

        let mut right_pane = if show_right || show_slim_locked_vault {
            Some(self.build_right_pane(
                vault_unlocked,
                &cfg,
                right_pane_width,
                cached_image,
                copied_badge.as_deref(),
                &palette,
                cx,
            ))
        } else {
            None
        };

        let chrome = PanelChromeCtx {
            palette: &palette,
            drawer_open,
            in_drawer_transition: drawer_layout.is_some(),
            extra_chrome_opacity: drawer_layout.map_or(if self.is_slim { 0.0 } else { 1.0 }, |l| {
                l.extra_chrome_opacity
            }),
            slim_visual,
            is_accounts,
            vault_unlocked,
            vault_policy: cfg.vault_unlock_policy,
            vault_timeout_minutes: cfg.vault_timeout_minutes,
            is_paused,
            mask_sensitive: cfg.mask_sensitive_preview,
            is_compact_single_line: cfg.list_item_style == ListItemStyle::CompactSingleLine,
            has_update_badge,
            ui_scale,
        };

        let top_bar = self.render_top_bar(&chrome, cx);
        let filter_strip = self.render_filter_strip(&chrome, cx);
        let quick_tag_strip =
            self.render_quick_tag_filter_strip(slim_visual, is_accounts, ui_scale, &palette, cx);
        let batch_header_strip =
            self.render_batch_manage_header_strip(slim_visual, is_accounts, ui_scale, &palette, cx);
        let paste_queue_banner =
            self.render_paste_queue_banner(slim_visual, ui_scale, &palette, cx);
        let update_banner = self.render_update_banner(slim_visual, ui_scale, &palette);
        let list_body = if show_slim_locked_vault {
            right_pane
                .take()
                .unwrap_or_else(|| div().into_any_element())
        } else {
            self.render_history_list(&chrome, cx)
        };
        let footer_bar = self.render_footer_bar(&chrome, count_text, cx);
        let toast_banner = self.render_toast_banner(slim_visual, ui_scale, body_px, &palette, cx);
        let batch_group_modal = self.render_batch_group_modal(ui_scale, &palette, cx);
        let note_group_modal = self.render_note_and_group_modal(ui_scale, &palette, cx);
        let confirm_clear_modal = self.render_confirm_clear_modal(ui_scale, &palette, cx);
        let color_picker_modal = self.render_color_picker_modal(ui_scale, &palette, cx);
        let lan_drop_modal = self.render_lan_drop_modal(ui_scale, &palette, cx);
        let group_popover_overlay =
            self.render_group_popover_overlay(slim_visual, ui_scale, &palette, cx);

        let row_drag_listener = {
            let weak_move = cx.weak_entity();
            let weak_up = cx.weak_entity();
            canvas(
                |_, _, _| (),
                move |_, _, window, _| {
                    let weak_move = weak_move.clone();
                    window.on_mouse_event(move |ev: &MouseMoveEvent, phase, window, cx| {
                        if !phase.capture() {
                            return;
                        }
                        let _ = weak_move.update(cx, |this, cx| {
                            this.observe_window_pointer_move(ev.position);
                            if this.row_icon_drag.is_some() {
                                this.handle_row_icon_drag_move(ev, window, cx);
                            }
                        });
                    });
                    let weak_up = weak_up.clone();
                    window.on_mouse_event(move |ev: &MouseUpEvent, phase, window, cx| {
                        if !phase.capture() || ev.button != MouseButton::Left {
                            return;
                        }
                        let _ = weak_up.update(cx, |this, cx| {
                            if this.row_icon_drag.is_some() {
                                this.handle_row_icon_drag_end(ev, window, cx);
                            }
                        });
                    });
                },
            )
            .absolute()
            .size(px(0.0))
        };

        let subform_focused = self.is_subform_focused(window, cx);
        div()
            .id("clipboardx-history-root")
            .track_focus(&self.focus_handle)
            .when(!subform_focused, |el| {
                el.key_context(actions::HISTORY_PANEL_KEY_CONTEXT)
            })
            .on_action(cx.listener(Self::handle_cycle_next_filter_tab))
            .on_action(cx.listener(Self::handle_cycle_prev_filter_tab))
            .capture_key_down(cx.listener(Self::handle_capture_key_down))
            .relative()
            .size_full()
            .rounded(px(cbx_model::LayoutSpec::WINDOW_RADIUS))
            .bg(palette.bg_window)
            .pt(px(pad_top))
            .pb(px(pad_bottom))
            .px(px(body_px))
            .font_family(ui_font_family())
            .text_color(palette.text_primary)
            .flex()
            .flex_col()
            .gap(px(outer_gap))
            .overflow_hidden()
            .child(row_drag_listener)
            .child(top_bar)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .flex()
                    .gap(px(body_gap))
                    .child(
                        div()
                            .when_some(drawer_layout, |el, layout| {
                                el.w(px(layout.left_w)).flex_shrink_0()
                            })
                            .when(drawer_layout.is_none() && show_right, |el| {
                                el.w(px(left_list_width)).flex_shrink_0()
                            })
                            .when(drawer_layout.is_none() && !show_right, |el| {
                                el.flex_1().min_w_0()
                            })
                            .h_full()
                            .flex()
                            .flex_col()
                            .gap(px(outer_gap))
                            .overflow_hidden()
                            .child(filter_strip)
                            .when_some(quick_tag_strip, |el, strip| el.child(strip))
                            .when_some(batch_header_strip, |el, strip| el.child(strip))
                            .when_some(paste_queue_banner, |el, banner| el.child(banner))
                            .when_some(update_banner, |el, banner| el.child(banner))
                            .child(
                                div()
                                    .flex_1()
                                    .min_h_0()
                                    .w_full()
                                    .overflow_hidden()
                                    .child(list_body),
                            ),
                    )
                    .when(show_right, |el| {
                        if let Some(layout) = drawer_layout {
                            el.child(
                                div()
                                    .w(px(layout.right_viewport_w))
                                    .flex_shrink_0()
                                    .h_full()
                                    .overflow_hidden()
                                    .when_some(right_pane, |d, pane| {
                                        d.child(
                                            div()
                                                .relative()
                                                .left(px(layout.right_slide_x))
                                                .w(px(layout.target_right_w))
                                                .h_full()
                                                .flex_shrink_0()
                                                .opacity(layout.right_opacity)
                                                .child(pane),
                                        )
                                    }),
                            )
                        } else {
                            el.child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .h_full()
                                    .overflow_hidden()
                                    .when_some(right_pane, |d, pane| d.child(pane)),
                            )
                        }
                    }),
            )
            .child(footer_bar)
            .when_some(toast_banner, |el, banner| el.child(banner))
            .when_some(batch_group_modal, |el, modal| el.child(modal))
            .when_some(note_group_modal, |el, modal| el.child(modal))
            .when_some(confirm_clear_modal, |el, modal| el.child(modal))
            .when_some(color_picker_modal, |el, modal| el.child(modal))
            .when_some(lan_drop_modal, |el, modal| el.child(modal))
            .when_some(group_popover_overlay, |el, overlay| el.child(overlay))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hover_state_stays_pinned_on_last_hovered_row_when_pointer_leaves() {
        let (active, ptr) = (None, None);
        let (active, ptr) = next_hover_state(active, ptr, 2, true);
        assert_eq!((active, ptr), (Some(2), Some(2)));
        let (active, ptr) = next_hover_state(active, ptr, 2, false);
        assert_eq!((active, ptr), (Some(2), None));
        let (active, ptr) = next_hover_state(active, ptr, 4, true);
        assert_eq!((active, ptr), (Some(4), Some(4)));
        let (active, ptr) = next_hover_state(active, ptr, 2, false);
        assert_eq!((active, ptr), (Some(4), Some(4)));
        let (active, ptr) = next_hover_state(active, ptr, 4, false);
        assert_eq!((active, ptr), (Some(4), None));
    }

    #[test]
    fn fluid_drawer_layout_matches_exact_slim_and_dual_endpoints_without_overflow() {
        let left_list_w = 316.0;
        let slim_w = 336.0;
        let dual_w = 768.0;

        let at_slim = compute_drawer_layout(
            DrawerTransitionVisual {
                open: 0.0,
                current_w: slim_w,
                slim_w,
                dual_w,
            },
            left_list_w,
            1.0,
        );
        assert!(!at_slim.show_right_drawer);
        assert_eq!(at_slim.pad_top, 10.0);
        assert_eq!(at_slim.pad_bottom, 10.0);
        assert_eq!(at_slim.body_px, 10.0);
        assert_eq!(at_slim.outer_gap, 7.0);
        assert_eq!(at_slim.body_gap, 0.0);
        assert_eq!(at_slim.left_w, 316.0);
        assert_eq!(at_slim.right_viewport_w, 0.0);
        assert_eq!(at_slim.extra_chrome_opacity, 0.0);

        let mid_w = 552.0;
        let at_mid = compute_drawer_layout(
            DrawerTransitionVisual {
                open: 0.5,
                current_w: mid_w,
                slim_w,
                dual_w,
            },
            left_list_w,
            1.0,
        );
        assert!(at_mid.show_right_drawer);
        assert_eq!(at_mid.left_w, 316.0);
        assert!(at_mid.right_opacity > 0.0 && at_mid.right_opacity < 1.0);
        let used = at_mid.body_px * 2.0 + at_mid.left_w + at_mid.body_gap + at_mid.right_viewport_w;
        assert!((used - mid_w).abs() < 0.01);

        let at_dual = compute_drawer_layout(
            DrawerTransitionVisual {
                open: 1.0,
                current_w: dual_w,
                slim_w,
                dual_w,
            },
            left_list_w,
            1.0,
        );
        assert!(at_dual.show_right_drawer);
        assert_eq!(at_dual.pad_top, 10.0);
        assert_eq!(at_dual.pad_bottom, 10.0);
        assert_eq!(at_dual.body_px, 10.0);
        assert_eq!(at_dual.outer_gap, 7.0);
        assert_eq!(at_dual.body_gap, 10.0);
        assert_eq!(at_dual.left_w, left_list_w);
        assert_eq!(at_dual.target_right_w, 422.0);
        assert_eq!(at_dual.right_viewport_w, at_dual.target_right_w);
        assert_eq!(at_dual.right_opacity, 1.0);
        assert_eq!(at_dual.right_slide_x, 0.0);
        assert_eq!(at_dual.extra_chrome_opacity, 1.0);
    }

    #[test]
    fn property_drawer_transition_locks_left_column_width_and_zero_slide_across_full_progress() {
        let slim_w = cbx_model::LayoutSpec::WINDOW_SLIM_WIDTH;
        let dual_w = cbx_model::LayoutSpec::WINDOW_DUAL_WIDTH;
        let left_w = cbx_model::LayoutSpec::LEFT_LIST_WIDTH;
        for step in 0..=40 {
            let open = step as f32 / 40.0;
            let cur_w = slim_w + (dual_w - slim_w) * open;
            let layout = compute_drawer_layout(
                DrawerTransitionVisual {
                    open,
                    current_w: cur_w,
                    slim_w,
                    dual_w,
                },
                left_w,
                1.0,
            );
            assert!(
                (layout.left_w - left_w).abs() < 1e-4,
                "left column width drifted at open={open}: {}",
                layout.left_w
            );
            assert_eq!(layout.right_slide_x, 0.0);
            assert_eq!(layout.target_right_w, 422.0);
        }
    }

    #[test]
    fn native_drag_flight_guard_blocks_reentrant_drag_and_releases_on_drop() {
        let flag = Arc::new(AtomicBool::new(false));
        let first = NativeDragFlightGuard::try_acquire(&flag);
        assert!(first.is_some());
        assert!(flag.load(Ordering::Acquire));
        assert!(NativeDragFlightGuard::try_acquire(&flag).is_none());
        drop(first);
        assert!(!flag.load(Ordering::Acquire));
        assert!(NativeDragFlightGuard::try_acquire(&flag).is_some());
    }
}
