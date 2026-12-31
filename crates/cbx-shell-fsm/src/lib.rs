#![forbid(unsafe_code)]

//! Pure-functional window shell state machine, deterministic focus stack, capability-driven
//! shell policies, input-session ownership, multi-monitor magnetic capsule geometry, and hover
//! triangle aim corridor.

pub mod dock_geometry;
pub mod focus_policy;
pub mod focus_stack;
pub mod fsm;
pub mod hover_corridor;
pub mod input_session;
pub mod mouse_hold;
mod panel_policy;
pub use panel_policy::{EditorFocus, PanelPolicy};
pub mod paste_queue;
pub mod placement;
pub mod policy;
mod popup_geometry;
pub mod reclaim;

// Explicit root re-exports: every name below is intentionally part of the crate facade.
pub use dock_geometry::{
    CAPSULE_IDLE_HEIGHT, CAPSULE_IDLE_WIDTH, CAPSULE_TOP_HEIGHT, CAPSULE_TOP_WIDTH,
    CapsuleCollapsePlan, CapsulePlacement, CapsuleSnapOutcome, DOCK_MARGIN_LOGICAL, DockEdge,
    DragVelocityTracker, HOVER_CARD_GAP, LogicalRect, PopupPositionInput, ResolvedPopupPlacement,
    ScreenRect, TRAY_MENU_HEIGHT, TRAY_MENU_WIDTH, TargetMonitorInput, clamp_height_to_work_area,
    clamp_remembered_origin_to_online_monitors, compute_capsule_collapse_plan,
    compute_capsule_snap_after_drag_with_velocity, compute_drawer_expand_origin,
    compute_initial_popup_logical_rect, compute_initial_tray_menu_logical_rect,
    compute_initial_tray_menu_logical_rect_scaled, compute_logical_hover_popup_rect,
    compute_panel_bounds_from_capsule, compute_popup_visual_origin, compute_resting_capsule_bounds,
    compute_slim_collapse_target, estimate_display_scale_factor,
    migrate_capsule_placement_to_monitor, project_drag_rect, resolve_popup_physical_placement,
    resolve_popup_target_work_area, snap_to_physical_px, tray_menu_scaled_size,
    update_placement_after_panel_drag,
};
pub use focus_policy::{
    FocusEffect, FocusInput, FocusPolicyCaps, FocusSurface, PanelExemptions, PanelStage,
    PointerPress, ShellFocusPolicy, TRAY_MENU_FOCUS_BLUR_GRACE_MS,
    TRAY_MENU_OUTSIDE_CLICK_GRACE_MS,
};
pub use focus_stack::{EscResolution, FocusStack, FocusTarget};
pub use fsm::{
    BLUR_DEBOUNCE_MS, FOREGROUND_LOCK_CLICK_GRACE_MS, FULLSCREEN_RESTORE_SUPPRESS_FOCUS_EXPAND_MS,
    OPEN_BLUR_SUPPRESS_MS, PASTE_SUPPRESS_FOCUS_EXPAND_MS, ShellInput, ShellLifecycle,
    ShellMachine, TOGGLE_HIDE_SUPPRESS_FOCUS_EXPAND_MS, TransientPopupSlotKind,
};
pub use hover_corridor::{
    EXTERNAL_CONTEXT_ROW_SWITCH_DWELL_MS, ExternalContextHoverAction, ExternalContextHoverTracker,
    FullscreenCapsuleAction, HOVER_BRIDGE_GRACE_MS, HOVER_OPEN_DEBOUNCE_MS,
    HOVER_SCRUB_COALESCE_MS, HoverAimTracker, HoverBridgeAction, HoverCardRect,
    HoverPopupLayoutInput, ScreenPoint, TRAY_RETRY_BACKOFF_SECS, TrayRetryState,
    compute_hover_card_screen_rect, estimate_hover_popup_on_left,
    evaluate_fullscreen_capsule_action, next_hover_bridge_action, point_in_triangle,
};
pub use input_session::{
    CancelReason, InputEffect, InputEvent, InputPhase, InputSession, KeyStroke, PRE_SHOW_QUEUE_CAP,
    PasteKind, SessionId, SessionPolicy, SummonKind,
};
pub use mouse_hold::{MOUSE_HOLD_MAX_DRIFT_LOGICAL_PX, MouseHoldOutcome, MouseHoldTriggerFsm};
pub use paste_queue::{PasteQueueSnapshot, QueueAdvanceOutcome, SequentialPasteQueue};
pub use policy::{
    ACTIVE_INPUT_PROMOTION_BLUR_SUPPRESS_MS, HoverExpandLockState, IDLE_DEEP_RECLAIM_SECS,
    IDLE_LIGHT_RECLAIM_SECS, IdleReclaimTier, MAIN_PANEL_WAYLAND_APP_ID,
    PASSIVE_OVERLAY_ANCHOR_SWITCH_GRACE_MS, PASSIVE_OVERLAY_OUTSIDE_CLICK_GRACE_MS, PanelFocusMode,
    SearchFocusTrigger, hover_popup_canvas_size_for, hover_popup_shadow_margin_for,
    initial_panel_focus_mode, merge_panel_cursor_coverage, next_idle_reclaim_tier,
    platform_meta_key_label_for, primary_shortcut_modifier_label_for, resolve_main_panel_app_id,
    resolve_visible_panel_topmost, should_focus_search_input,
    should_promote_hover_expanded_to_focused, should_remember_window_on_launch_for,
    should_restore_main_focus_from_hover_preview, should_use_toolkit_window_move_for_blind_drag,
    uses_custom_hover_popup_shadow_for, uses_fixed_hover_popup_canvas_for,
    uses_wayland_client_decorations,
};
pub use reclaim::{
    DEEP_IDLE_POST_TEARDOWN_TRIM_DELAY_MS, STANDBY_BACKGROUND_TRIM_COOLDOWN_SECS, StandbyPanel,
    StandbyReclaim, should_reset_idle_reclaim_on_history_change,
    should_reset_idle_reclaim_on_wakeup, should_run_standby_background_trim, standby_reclaim,
};
