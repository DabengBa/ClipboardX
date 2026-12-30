#![forbid(unsafe_code)]

//! Primary clipboard history and password-isolated account-vault panel state,
//! drawer transition metrics, spring tab tracking, lifecycle controls, test hooks, and root `Render`.

mod actions;
#[cfg(test)]
mod activation_intent_tests;
#[cfg(test)]
mod async_cold_load_tests;
mod async_preview;
mod batch_actions;
mod chrome;
pub mod clean_transform_strip;
pub mod color_picker;
mod dialogs;
mod drag_paste;
pub mod group_popover;
mod hover_guard;
mod lan_drop_modal;
mod list_view;
pub mod overlays;
mod ports;
pub mod preview;
pub mod preview_cache;
pub mod preview_loader;
mod query_scheduler;
mod right_pane;
mod shared_ui;
mod shortcut_dispatch;
#[cfg(test)]
mod summon_context_tests;
mod summon_projection;
mod tag_editor;
#[cfg(any(test, feature = "test-support"))]
mod test_hooks;
mod toolbox_popover;
mod topbar_tooltips;
mod undo;
#[cfg(test)]
mod vault_async_unlock_tests;
#[cfg(test)]
mod vault_async_write_tests;
mod vault_auth;

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use cbx_domain::{
    ClipItem, ClipItemId, ClipKind, ClipSummary, DatasetEpoch, FilterTab, Group, GroupId,
    ListItemStyle, PrivacyEpoch, SmartSubtype, TextTransformKind, VaultEntryId, VaultRowMeta,
};
use cbx_shell_fsm::{FocusStack, FocusTarget, SearchFocusTrigger, should_focus_search_input};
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

pub use self::ports::{HistoryPanelPorts, ProjectionRebuilder};
use crate::chrome::PanelChromeCtx;
use crate::color_picker::ColorPickerOverlayState;
use crate::drag_paste::MultiSelection;
use crate::group_popover::GroupPopoverState;
use crate::hover_guard::PointerDeadzoneGuard;
use crate::lan_drop_modal::LanDropModalState;
use crate::preview::{PreparedPreview, clamp_textarea_preview_text};
use crate::preview_cache::{BoundedPreviewCache, ImageViewportState, search_placeholder_for_tab};
use crate::query_scheduler::{SingleFlightQueryCoordinator, allocate_view_instance_id};
pub use crate::undo::HistoryUndo;
use cbx_ui_core::focus_driver::{focus_raw_handle, focus_text_input, focus_text_input_in_place};
use cbx_ui_core::image_registry::ImageRegistry;
use cbx_ui_core::image_registry::{
    CachedGpuImage, ImagePreviewLoadTier, resolve_image_preview_load_tier,
};
use cbx_ui_core::platform_bridge::window_shadow_margin;
pub use cbx_ui_core::view_types::{HoverPreviewRequest, HoverPreviewTarget, PanelRequest};
use cbx_ui_vault::VaultUiState;

pub use self::overlays::ContextMenuAction;

pub(crate) const WARM_THUMB_BATCH: usize = 12;
pub(crate) const SLIM_LIST_TOP_LOGICAL_Y: f32 = 76.0;
pub(crate) const INITIAL_FETCH_LIMIT: usize = 120;
pub(crate) const MAX_FETCH_LIMIT: usize = 10_000;
pub(crate) const SEARCH_DEBOUNCE_MS: u64 = 60;

/// Spring parameters (`k = 420, d = 34`) driving the 8-tab active pill indicator.
pub(crate) const FILTER_TAB_SPRING_CONFIG: SpringConfig = SpringConfig {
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
pub enum RowEntry {
    Clip(Box<ClipSummary>),
    Vault(VaultRowMeta),
}

/// Immutable activation intent captured at pointer-down / shortcut trigger time, binding
/// stable clip identity, persisted version fingerprint, view/query generation, authorization
/// epochs, and remembered foreground target so mid-flight list/dataset/target changes never
/// resolve by row index or cross-dataset ID reuse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedClipIntent {
    pub(crate) transform: Option<cbx_domain::TextTransformKind>,
    pub(crate) version: cbx_domain::ClipVersionFingerprint,
    pub(crate) view_id: cbx_domain::ViewInstanceId,
    pub(crate) query_gen: cbx_domain::QueryGeneration,
    pub(crate) precondition: cbx_domain::ActivationPrecondition,
}

#[derive(Clone, Copy)]
enum DeferredActivationTarget {
    Selection,
    CopyAndDismiss,
    Slot(usize),
}

impl DeferredActivationTarget {
    fn index(self, selected: Option<usize>) -> Option<usize> {
        match self {
            Self::Selection | Self::CopyAndDismiss => selected,
            Self::Slot(index) => Some(index),
        }
    }
}

struct PendingActivation {
    intent: CapturedClipIntent,
    target: DeferredActivationTarget,
    started: std::time::Instant,
}

#[derive(Debug, Clone)]
pub(crate) struct RowIconDragState {
    pub(crate) item_id: ClipItemId,
    pub(crate) intent: CapturedClipIntent,
    pub(crate) source_row_index: usize,
    pub(crate) is_top_pinned: bool,
    pub(crate) start_pos: Point<Pixels>,
    pub(crate) active: bool,
    pub(crate) target_pinned_index: Option<usize>,
}

/// RAII re-entrancy guard ensuring at most one modal OS native drag loop is active at a time.
pub(crate) struct NativeDragFlightGuard(Arc<AtomicBool>);

impl NativeDragFlightGuard {
    pub(crate) fn try_acquire(flag: &Arc<AtomicBool>) -> Option<Self> {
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
pub(crate) struct ToastBanner {
    pub(crate) message: String,
    pub(crate) shown_at: Instant,
    pub(crate) undoable: bool,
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
    let pad_x = spx(ui_scale, 10.0);
    let dual_col_gap = spx(ui_scale, cbx_domain::LayoutSpec::DUAL_COLUMN_GAP);

    let pad_top = lerp_f32(spx(ui_scale, 9.0), spx(ui_scale, 10.0), open);
    let pad_bottom = spx(ui_scale, 9.0);
    let body_px = pad_x;
    let outer_gap = lerp_f32(spx(ui_scale, 6.0), spx(ui_scale, 7.0), open);
    let body_gap = lerp_f32(0.0, dual_col_gap, open);

    let slim_inner_w = (dt.slim_w - pad_x * 2.0).max(120.0);
    let avail_w = (dt.current_w - body_px * 2.0).max(120.0);
    let left_w = lerp_f32(slim_inner_w, left_list_width, open).min(avail_w);
    let right_viewport_w = (avail_w - left_w - body_gap).max(0.0);
    let target_right_w = (dt.dual_w - pad_x * 2.0 - left_list_width - dual_col_gap).max(160.0);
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

use self::shared_ui::{ActiveOverlay, preview_text_fingerprint};

pub(crate) fn filter_tab_index(tab: FilterTab) -> usize {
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
    pub(crate) ports: HistoryPanelPorts,
    pub(crate) images: Rc<ImageRegistry>,
    pub(crate) on_request: Rc<dyn Fn(PanelRequest)>,
    pub(crate) focus_handle: FocusHandle,
    pub(crate) focus_stack: FocusStack,
    pub(crate) search_input: Entity<InputState>,
    pub(crate) alias_input: Entity<InputState>,
    pub(crate) alias_editing_id: Option<ClipItemId>,
    pub(crate) group_input: Entity<InputState>,
    pub(crate) group_editing_id: Option<ClipItemId>,
    pub(crate) tag_input: Entity<InputState>,
    pub(crate) content_input: Entity<TextareaState>,
    pub(crate) content_editing_id: Option<ClipItemId>,
    pub(crate) preview_textarea: Entity<TextareaState>,
    pub(crate) last_synced_preview_sig: Option<(ClipItemId, u64, usize)>,
    pub(crate) vault_totp_cache:
        RefCell<Option<(VaultEntryId, u64, Option<cbx_domain::TotpSnapshot>)>>,
    pub(crate) color_picker: Option<ColorPickerOverlayState>,
    pub(crate) lan_drop: Option<LanDropModalState>,
    pub(crate) group_popover: GroupPopoverState,
    pub(crate) toolbox_popover_open: bool,
    pub(crate) text_clean_session: Option<Rc<CapturedClipIntent>>,
    pub(crate) text_clean_copy_only: bool,
    pub(crate) text_clean_hovered_kind: Option<TextTransformKind>,
    pub(crate) confirm_clear_open: bool,
    pub(crate) batch_manage_mode: bool,
    pub(crate) batch_group_modal_open: bool,
    pub(crate) scoped_clear_ids: Option<Vec<ClipItemId>>,
    pub(crate) fit_preview: Option<cbx_ui_core::image_decode::FitPreview>,
    pub(crate) image_viewport: ImageViewportState,
    pub(crate) vault_ui: VaultUiState,
    _subscriptions: Vec<Subscription>,
    /// Last IME composition state reported to the shell.
    ime_composing: bool,
    pub(crate) list_state: ListState,

    pub(crate) palette: ThemePalette,
    pub(crate) is_slim: bool,
    pub(crate) drawer_transition: Option<DrawerTransitionVisual>,
    pub(crate) window_pinned: bool,
    pub(crate) brand_pin_hovered: bool,

    navigation_origin: (DatasetEpoch, PrivacyEpoch),
    pub(crate) active_tab: FilterTab,
    pub(crate) last_search_placeholder_is_accounts: Option<bool>,
    pub(crate) tab_spring: SpringState,
    pub(crate) tab_spring_last_tick: Option<Instant>,
    pub(crate) tab_anim_scheduled: bool,
    pub(crate) active_group: Option<GroupId>,
    pub(crate) groups: Vec<Group>,
    pub search_query: String,
    focused_search_first_key: Option<u8>,
    pub(crate) pending_search_query: Option<String>,
    pub(crate) search_debounce_task: Option<Task<()>>,
    pub(crate) list_invalid_regex: Option<String>,
    pub(crate) list_query_error: Option<String>,
    vault_view_epoch: (cbx_domain::DatasetEpoch, cbx_domain::VaultEpoch),
    pub(crate) query_coordinator: SingleFlightQueryCoordinator,
    pub(crate) query_task: Option<Task<()>>,
    pub(crate) fetch_limit: usize,
    pub(crate) rows: Rc<[RowEntry]>,
    pub(crate) total_count: u64,
    pub(crate) first_screen_confirmed: bool,
    pub(crate) active_index: Option<usize>,
    pub(crate) pointer_hovered_index: Option<usize>,
    pub(crate) hover_deadzone: PointerDeadzoneGuard,
    pending_activation: Option<PendingActivation>,
    pub(crate) pressed_clip_intent: Option<CapturedClipIntent>,
    pub(crate) multi_selection: MultiSelection,
    pub(crate) undo_stack: HistoryUndo,
    pub(crate) row_icon_drag: Option<RowIconDragState>,
    pub(crate) native_drag_in_flight: Arc<AtomicBool>,
    pub(crate) revealed_sensitive_id: Option<ClipItemId>,
    pub(crate) external_context_anchor_row: Option<usize>,
    pending_context_open: Option<(u64, std::rc::Weak<[RowEntry]>)>,
    pub(crate) selected_item: Option<ClipItem>,
    preview_version: std::cell::OnceCell<cbx_domain::ClipVersionFingerprint>,
    pub(crate) selected_item_hydrated: bool,
    pub(crate) prepared_preview: Option<PreparedPreview>,
    pub(crate) item_cache: BoundedPreviewCache,
    pub(crate) preview_load_task: Option<Task<()>>,
    pub(crate) preview_load_gen: u64,
    pub(crate) preview_load_error: Option<(ClipItemId, String)>,
    pub(crate) warm_task: Option<Task<()>>,
    pub(crate) warm_gen: u64,
    pub(crate) content_edit_load_task: Option<Task<()>>,
    pub(crate) content_edit_load_gen: u64,
    pub(crate) lan_drop_sync_task: Option<Task<()>>,
    pub(crate) lan_drop_sync_gen: u64,
    pub(crate) drag_prepare_task: Option<Task<()>>,
    pub(crate) drag_prepare_gen: u64,
    pub(crate) selected_vault: Option<VaultRowMeta>,
    pub(crate) revealed_vault_secret: Option<(VaultEntryId, Zeroizing<String>)>,
    pub(crate) vault_initialized: bool,
    pub(crate) vault_has_passphrase: bool,
    pub(crate) vault_auth_gen: u64,
    pub(crate) vault_auth_in_flight: Option<vault_auth::VaultAuthRequestKind>,
    pub(crate) vault_auth_task: Option<Task<()>>,
    pub(crate) cached_image: Option<(ClipItemId, CachedGpuImage)>,
    pub(crate) cached_image_full_res: bool,
    pub(crate) image_load_attempted: Option<(
        ClipItemId,
        cbx_ui_core::image_registry::ImagePreviewLoadTier,
    )>,
    pub(crate) last_panel_height: f32,
    pub(crate) copied_feedback: Option<(String, Instant)>,
    pub(crate) copied_clear_task: Option<Task<()>>,
    pub(crate) toast_banner: Option<ToastBanner>,
    pub(crate) toast_clear_task: Option<Task<()>>,
    pub(crate) vault_delete_confirm_task: Option<Task<()>>,
    pub(crate) deferred_allocator_trim_task: Option<Task<()>>,
}

impl Focusable for HistoryPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

/// Navigation preserved when the shell unloads a history view.
pub struct HistoryNavigation {
    data_epoch: DatasetEpoch,
    privacy_epoch: PrivacyEpoch,
    tab: FilterTab,
    group: Option<GroupId>,
    query: zeroize::Zeroizing<String>,
}

impl HistoryNavigation {
    pub fn is_current(&self, dataset: DatasetEpoch, privacy: PrivacyEpoch) -> bool {
        self.data_epoch == dataset && self.privacy_epoch == privacy
    }
}

impl HistoryPanel {
    pub fn standby_navigation(&self) -> Option<HistoryNavigation> {
        let (data_epoch, _, privacy_epoch) = self.ports.query().live_epochs();
        if self.navigation_origin != (data_epoch, privacy_epoch) {
            return None;
        }
        let query = if self.active_tab == FilterTab::Accounts {
            String::new()
        } else {
            self.pending_search_query
                .as_ref()
                .unwrap_or(&self.search_query)
                .clone()
        };
        Some(HistoryNavigation {
            data_epoch,
            privacy_epoch,
            tab: self.active_tab,
            group: self.active_group,
            query: zeroize::Zeroizing::new(query),
        })
    }

    /// Attaches the detached history-session undo owner to this view generation.
    pub fn set_undo_owner(&mut self, owner: HistoryUndo) {
        self.undo_stack = owner;
    }

    /// Shared image caches this panel renders from.
    pub fn image_registry(&self) -> Rc<ImageRegistry> {
        Rc::clone(&self.images)
    }

    /// Constructs a new panel bound to narrow capability ports, shared image caches, and window controls.
    pub fn new(
        ports: HistoryPanelPorts,
        images: Rc<ImageRegistry>,
        on_request: Rc<dyn Fn(PanelRequest)>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        Self::with_navigation(ports, images, on_request, None, window, cx)
    }

    pub fn with_navigation(
        ports: HistoryPanelPorts,
        images: Rc<ImageRegistry>,
        on_request: Rc<dyn Fn(PanelRequest)>,
        navigation: Option<HistoryNavigation>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let cfg = ports.config().snapshot_config();
        let palette = ThemePalette::resolve_for_config(&cfg, window.appearance());

        let is_slim = cfg.window.is_compact_mode;
        let (data_epoch, _, privacy_epoch) = ports.query().live_epochs();
        let (active_tab, active_group, search_query) = navigation
            .filter(|nav| nav.is_current(data_epoch, privacy_epoch))
            .map_or((FilterTab::All, None, String::new()), |nav| {
                let tab = if is_slim && !FilterTab::ALL_FULL.contains(&nav.tab) {
                    FilterTab::All
                } else {
                    nav.tab
                };
                (tab, nav.group, nav.query.to_string())
            });

        let focus_handle = cx.focus_handle();
        let search_input = cx.new(|cx| {
            let mut input = InputState::new(window, cx)
                .placeholder(search_placeholder_for_tab(active_tab).to_string());
            if !search_query.is_empty() {
                input.set_value(search_query.clone(), window, cx);
            }
            input
        });
        let alias_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(cbx_config::t!("preview.alias_placeholder").to_string())
        });
        let group_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(cbx_config::t!("groups.create_placeholder").to_string())
        });
        let tag_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(cbx_config::t!("tags.input_placeholder").to_string())
        });
        let content_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .soft_wrap(true)
                .placeholder(cbx_config::t!("editor.placeholder").to_string())
        });
        let preview_textarea = cx.new(|cx| TextareaState::new(window, cx).soft_wrap(true));

        let vault_ui = VaultUiState::default();

        let ime_subs = vec![
            cx.observe(&search_input, |this, _, cx| this.sync_ime_composition(cx)),
            cx.observe(&alias_input, |this, _, cx| this.sync_ime_composition(cx)),
            cx.observe(&group_input, |this, _, cx| this.sync_ime_composition(cx)),
            cx.observe(&tag_input, |this, _, cx| this.sync_ime_composition(cx)),
            cx.observe(&content_input, |this, _, cx| this.sync_ime_composition(cx)),
        ];

        let search_sub = cx.subscribe_in(&search_input, window, |this, _, event, window, cx| {
            this.handle_search_input_edit(event, window, cx);
        });
        let search_blur_sub = cx.subscribe(&search_input, |this, _, event: &InputEvent, _| {
            if matches!(event, InputEvent::Blur) {
                this.focused_search_first_key = None;
            }
        });

        let alias_sub = cx.subscribe_in(&alias_input, window, |this, state, ev, window, cx| {
            if matches!(ev, InputEvent::PressEnter { .. }) && !state.read(cx).is_composing() {
                this.commit_alias_edit(window, cx);
            }
        });

        let group_sub = cx.subscribe_in(
            &group_input,
            window,
            |this, state, ev, window, cx| match ev {
                InputEvent::Change => {
                    if this.group_popover.error_message.take().is_some() {
                        cx.notify();
                    }
                }
                InputEvent::PressEnter { .. } if !state.read(cx).is_composing() => {
                    this.commit_group_create(window, cx);
                }
                _ => {}
            },
        );

        let tag_sub = cx.subscribe_in(&tag_input, window, |this, state, ev, window, cx| {
            if matches!(ev, InputEvent::PressEnter { .. }) && !state.read(cx).is_composing() {
                this.commit_tag_input_add(window, cx);
            }
        });

        focus_raw_handle(&focus_handle, window, cx);

        let initial_stride =
            cfg.scaled_list_row_stride_for(cbx_domain::LayoutSpec::LIST_ROW_HEIGHT, 2.0);

        let (dataset_epoch, vault_epoch, _) = ports.query().live_epochs();
        let mut panel = Self {
            vault_view_epoch: (dataset_epoch, vault_epoch),
            ports,
            images,
            on_request,
            focus_handle,
            focus_stack: FocusStack::new(FocusTarget::ClipList),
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
            vault_totp_cache: RefCell::new(None),
            color_picker: None,
            lan_drop: None,
            group_popover: GroupPopoverState::default(),
            toolbox_popover_open: false,
            text_clean_session: None,
            text_clean_copy_only: false,
            text_clean_hovered_kind: None,
            confirm_clear_open: false,
            batch_manage_mode: false,
            batch_group_modal_open: false,
            scoped_clear_ids: None,
            fit_preview: None,
            image_viewport: ImageViewportState::new(),
            vault_ui,
            _subscriptions: ime_subs
                .into_iter()
                .chain([search_sub, search_blur_sub, alias_sub, group_sub, tag_sub])
                .collect(),
            ime_composing: false,
            list_state: ListState::new(0, ListAlignment::Top, px(240.0))
                .with_uniform_item_height(px(initial_stride)),
            palette,
            is_slim,
            drawer_transition: None,
            window_pinned: false,
            brand_pin_hovered: false,
            navigation_origin: (data_epoch, privacy_epoch),
            active_tab,
            last_search_placeholder_is_accounts: Some(active_tab == FilterTab::Accounts),
            tab_spring: SpringState::new(
                filter_tab_index(active_tab) as f32,
                0.0,
                FILTER_TAB_SPRING_CONFIG,
            ),
            tab_spring_last_tick: None,
            tab_anim_scheduled: false,
            active_group,
            groups: Vec::new(),
            search_query,
            focused_search_first_key: None,
            pending_search_query: None,
            search_debounce_task: None,
            list_invalid_regex: None,
            list_query_error: None,
            query_coordinator: SingleFlightQueryCoordinator::new(allocate_view_instance_id()),
            query_task: None,
            fetch_limit: INITIAL_FETCH_LIMIT,
            rows: Rc::from([]),
            total_count: 0,
            first_screen_confirmed: false,
            active_index: None,
            pointer_hovered_index: None,
            hover_deadzone: PointerDeadzoneGuard::new(),
            pending_activation: None,
            pressed_clip_intent: None,
            multi_selection: MultiSelection::new(),
            undo_stack: HistoryUndo::new(),
            row_icon_drag: None,
            native_drag_in_flight: Arc::new(AtomicBool::new(false)),
            revealed_sensitive_id: None,
            external_context_anchor_row: None,
            pending_context_open: None,
            selected_item: None,
            preview_version: std::cell::OnceCell::new(),
            selected_item_hydrated: false,
            prepared_preview: None,
            item_cache: BoundedPreviewCache::new(),
            preview_load_task: None,
            preview_load_gen: 0,
            preview_load_error: None,
            warm_task: None,
            warm_gen: 0,
            content_edit_load_task: None,
            content_edit_load_gen: 0,
            lan_drop_sync_task: None,
            lan_drop_sync_gen: 0,
            drag_prepare_task: None,
            drag_prepare_gen: 0,
            selected_vault: None,
            revealed_vault_secret: None,
            vault_initialized: false,
            vault_has_passphrase: false,
            vault_auth_gen: 0,
            vault_auth_in_flight: None,
            vault_auth_task: None,
            cached_image: None,
            cached_image_full_res: false,
            image_load_attempted: None,
            last_panel_height: cfg.effective_window_height(),
            copied_feedback: None,
            copied_clear_task: None,
            toast_banner: None,
            toast_clear_task: None,
            vault_delete_confirm_task: None,
            deferred_allocator_trim_task: None,
        };
        actions::ensure_history_panel_key_bindings(cx);
        panel.arm_hover_selection_deadzone(Instant::now());
        panel.apply_nonblocking_summon_projection(cx, true);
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
    pub(crate) fn toggle_brand_window_pin(&mut self, cx: &mut Context<'_, Self>) {
        self.window_pinned = !self.window_pinned;
        if !self.window_pinned {
            self.brand_pin_hovered = false;
        }
        cx.notify();
        (self.on_request)(PanelRequest::ToggleWindowPin);
    }

    /// Requests hiding the main panel while resetting any temporary window pin back to the brand icon.
    pub(crate) fn request_hide_window(&mut self, cx: &mut Context<'_, Self>) {
        if self.window_pinned || self.brand_pin_hovered {
            self.window_pinned = false;
            self.brand_pin_hovered = false;
            cx.notify();
        }
        (self.on_request)(PanelRequest::HideWindow);
    }

    /// Closes every active inline editor (`alias`, `group`, `content`) in one place so tab
    /// switches and row selection never leave a stale editing form open.
    pub(crate) fn close_inline_editors(&mut self) {
        self.alias_editing_id = None;
        self.group_editing_id = None;
        self.content_editing_id = None;
    }

    /// Closes every modal dialog and transient popover (stopping any active LAN drop port).
    pub(crate) fn close_all_modals_and_popovers(&mut self) {
        self.close_transient_overlays_for_open();
        self.confirm_clear_open = false;
        self.scoped_clear_ids = None;
        self.batch_group_modal_open = false;
        self.color_picker = None;
        let _ = self.stop_lan_drop_server();
    }

    /// Returns the single highest-priority active overlay or inline editor surface, unifying
    /// `Escape` dismissal priority, blur-exemption checks, and [`FocusStack`] synchronization.
    fn active_overlay(&self) -> ActiveOverlay {
        if self.is_lan_drop_open() {
            ActiveOverlay::LanDrop
        } else if self.is_color_picker_open() {
            ActiveOverlay::ColorPicker
        } else if self.batch_group_modal_open {
            ActiveOverlay::BatchGroup
        } else if self.confirm_clear_open {
            ActiveOverlay::ConfirmClear
        } else if self.is_toolbox_popover_open() {
            ActiveOverlay::ToolboxPopover
        } else if self.text_clean_session.is_some() {
            ActiveOverlay::TextCleanPopover
        } else if self.is_group_popover_open() {
            ActiveOverlay::GroupPopover
        } else if self.external_context_anchor_row.is_some() {
            ActiveOverlay::ExternalContextMenu
        } else if self.vault_ui.editor_open {
            ActiveOverlay::VaultEditor
        } else if self.content_editing_id.is_some() {
            ActiveOverlay::ContentEditor
        } else if self.alias_editing_id.is_some() || self.group_editing_id.is_some() {
            ActiveOverlay::OrganizeEditor
        } else {
            ActiveOverlay::None
        }
    }

    /// Synchronizes the embedded [`FocusStack`] with the active tab and topmost overlay layer.
    pub(crate) fn sync_focus_stack(&mut self) {
        let vault_unlocked = self.ports.query().render_snapshot().vault_unlocked;
        self.focus_stack
            .reset_for_panel_open(self.active_tab, vault_unlocked);
        if let Some(layer) = self.active_overlay().focus_target() {
            self.focus_stack.push(layer);
        }
    }

    /// Returns `true` while an inline form or context popover is open and blur-auto-hide must pause.
    pub fn is_editing_inline(&self) -> bool {
        !matches!(
            self.active_overlay(),
            ActiveOverlay::None | ActiveOverlay::ExternalContextMenu
        )
    }

    /// Returns `true` while the user is dragging a clip row (pin reorder or OS native drag-out).
    pub fn is_dragging_clip(&self) -> bool {
        self.row_icon_drag.is_some()
            || self.native_drag_in_flight.load(Ordering::Acquire)
            || self.ports.desktop().is_native_drag_active()
    }

    /// Returns `true` when focus loss should be ignored (temporarily pinned window, editing form,
    /// active IME composition, active clip drag, or OS modal file dialog).
    /// Returns `true` when an in-panel transient modal, inline subform, IME composition, clip drag,
    /// or native file dialog temporarily holds the panel open without entering `PinnedBystander`.
    pub fn is_transient_hold_exempt(&self, cx: &App) -> bool {
        self.is_editing_inline_form()
            || self.confirm_clear_open
            || self.batch_group_modal_open
            || self.is_color_picker_open()
            || self.has_active_ime_composition(cx)
            || self.is_dragging_clip()
            || self.ports.shell().has_active_modal_dialog()
    }

    pub fn is_blur_exempt(&self, cx: &App) -> bool {
        self.window_pinned || self.is_transient_hold_exempt(cx)
    }

    /// Closes all transient popovers and any open external context menu before opening another
    /// overlay surface or switching rows, enforcing strict single-overlay mutual exclusion.
    fn open_text_clean_session(&mut self) {
        let Some(item) = self.selected_item.as_ref() else {
            return;
        };
        let Some(intent) = self.capture_clip_intent_for_id(item.summary.id) else {
            return;
        };
        if !intent.version.matches_summary(&item.summary) {
            return;
        }
        self.close_transient_overlays_for_open();
        self.text_clean_session = Some(Rc::new(intent));
    }

    fn owns_text_clean_session(&self, session: &Rc<CapturedClipIntent>) -> bool {
        self.text_clean_session
            .as_ref()
            .is_some_and(|current| Rc::ptr_eq(current, session))
    }

    fn close_inline_popovers(&mut self) {
        self.close_toolbox_popover();
        self.close_group_popover();
        self.text_clean_session = None;
        self.text_clean_hovered_kind = None;
    }

    pub(crate) fn close_transient_overlays_for_open(&mut self) {
        self.close_inline_popovers();
        if self.external_context_anchor_row.is_some() {
            self.external_context_anchor_row = None;
            (self.on_request)(PanelRequest::CloseExternalContextMenu);
        }
    }

    /// Closes transient overlay popovers, clears multi-selection when the panel is unpinned, and
    /// zeroizes any revealed vault secret when the panel loses focus or hides.
    pub fn dismiss_transient_popovers(&mut self, cx: &mut Context<'_, Self>) -> bool {
        self.pending_activation = None;
        let clear_batch = !self.window_pinned;
        let stopped_lan_drop = self.stop_lan_drop_server();
        let had = stopped_lan_drop
            || self.is_group_popover_open()
            || self.is_toolbox_popover_open()
            || self.text_clean_session.is_some()
            || self.confirm_clear_open
            || (clear_batch && (self.batch_manage_mode || !self.multi_selection.is_empty()))
            || self.batch_group_modal_open
            || self.color_picker.is_some()
            || self.revealed_vault_secret.is_some();
        self.close_group_popover();
        self.close_toolbox_popover();
        self.text_clean_session = None;
        self.text_clean_hovered_kind = None;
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
            || self.is_group_popover_text_editing()
    }

    /// Returns `true` when the top search text input currently owns keyboard focus.
    pub fn is_search_focused(&self, window: &Window, cx: &App) -> bool {
        self.search_input
            .read(cx)
            .focus_handle(cx)
            .is_focused(window)
    }

    /// Transfers keyboard focus according to [`should_focus_search_input`]: focuses the search
    /// input for explicit user actions and accepted text, and keeps focus on the panel
    /// root handle for every automatic summon, restore, hotkey release, or submodal dismissal.
    pub fn focus_for_trigger(
        &mut self,
        trigger: SearchFocusTrigger,
        window: &mut Window,
        cx: &mut App,
    ) {
        if should_focus_search_input(trigger, allows_search_focus()) {
            self.pending_activation = None;
            focus_text_input(&self.search_input, None, window, cx);
        } else {
            focus_raw_handle(&self.focus_handle, window, cx);
        }
    }

    /// Keep literal passive typing subject to the summon-key guard without activating the OS window.
    pub fn focus_search_in_place(&mut self, window: &mut Window, cx: &mut App) {
        if should_focus_search_input(SearchFocusTrigger::TypedCharacter, allows_search_focus()) {
            self.pending_activation = None;
            focus_text_input_in_place(&self.search_input, window, cx);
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
    pub fn restore_root_focus_if_unlocked(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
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
                cbx_config::t!("preview.alias_placeholder").to_string(),
                window,
                cx,
            )
        });
        self.group_input.update(cx, |s, cx| {
            s.set_placeholder(
                cbx_config::t!("groups.create_placeholder").to_string(),
                window,
                cx,
            )
        });
        self.tag_input.update(cx, |s, cx| {
            s.set_placeholder(
                cbx_config::t!("tags.input_placeholder").to_string(),
                window,
                cx,
            )
        });
        self.content_input.update(cx, |s, cx| {
            s.set_placeholder(cbx_config::t!("editor.placeholder").to_string(), window, cx)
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
            self.cancel_active_preview_load();
            self.batch_manage_mode = false;
            self.batch_group_modal_open = false;
            self.scoped_clear_ids = None;
            self.multi_selection.clear();
            self.image_viewport.reset();
            if self.cached_image_full_res {
                for img in self.images.drain_full_image_cache() {
                    self.images.enqueue_evicted_gpu_image(img);
                }
            }
            self.replace_cached_image(None, false);
        }
        self.ports.config().set_compact_mode(target_slim);

        if target_slim && !FilterTab::ALL_FULL.contains(&self.active_tab) {
            self.active_tab = FilterTab::All;
            let idx = filter_tab_index(self.active_tab) as f32;
            self.tab_spring.position = idx;
            self.tab_spring.target = idx;
            self.tab_spring.velocity = 0.0;
        }
        self.refresh_items_with_scroll(cx, false);
        if !target_slim {
            self.load_preview_entry(cx);
        }
        self.sync_search_placeholder_for_tab(true, window, cx);
        cx.notify();
    }

    /// Requests the shell controller to perform a smooth slim <-> dual drawer toggle.
    pub fn toggle_compact(&mut self, _window: &mut Window, _cx: &mut Context<'_, Self>) {
        (self.on_request)(PanelRequest::HoverPreview(None));
        (self.on_request)(PanelRequest::ToggleCompact);
    }

    pub(crate) fn retarget_tab_spring(&mut self, tab: FilterTab) {
        let target_idx = filter_tab_index(tab) as f32;
        if self
            .ports
            .config()
            .snapshot_config()
            .portable
            .smooth_collapse_animation
        {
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

    pub(crate) fn current_list_row_stride(&self, cfg: &cbx_domain::AppConfig) -> f32 {
        cfg.scaled_list_row_stride_for(
            cbx_domain::LayoutSpec::LIST_ROW_HEIGHT,
            cbx_domain::LayoutSpec::LIST_ROW_GAP,
        )
    }

    /// Coalesces a deferred OS allocator trim after new image textures enter the render pipeline
    /// so transient pages left by GPUI's background PNG decoder are returned promptly.
    fn schedule_deferred_allocator_trim_if_needed(&mut self, cx: &mut Context<'_, Self>) {
        if !self.images.take_deferred_allocator_trim() {
            return;
        }
        let runtime = self.ports.clone();
        self.deferred_allocator_trim_task = Some(cx.spawn(async move |_, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(350))
                .await;
            runtime.desktop().trim_allocator_caches();
        }));
    }
}

#[path = "history_render.rs"]
mod history_render;

#[cfg(test)]
mod tests;
