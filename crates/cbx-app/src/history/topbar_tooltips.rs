//! Tooltip catalog, dynamic state resolver, and GPUI attachment helper for the 9 icon-only
//! top-toolbar controls in the main history panel.

use cbx_model::ShortcutAction;
use cbx_ui_primitives::{COMPACT_TOOLTIP_SHOW_DELAY, ThemePalette, build_compact_tooltip};
use gpui_kit::{SharedString, StatefulInteractiveElement};

/// Exhaustive catalog of icon-only buttons rendered in the main panel top toolbar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum TopbarIconButton {
    BrandWindowPin,
    SequentialQueue,
    ScreenColorPicker,
    LanQuickDrop,
    GroupFilter,
    BatchManage,
    CompactToggle,
    Settings,
    ClosePanel,
}

impl TopbarIconButton {
    #[cfg(test)]
    pub(super) const ALL: [Self; 9] = [
        Self::BrandWindowPin,
        Self::SequentialQueue,
        Self::ScreenColorPicker,
        Self::LanQuickDrop,
        Self::GroupFilter,
        Self::BatchManage,
        Self::CompactToggle,
        Self::Settings,
        Self::ClosePanel,
    ];

    /// Stable GPUI element ID and debug selector matching the rendered toolbar control.
    #[cfg(test)]
    pub(super) const fn element_id(self) -> &'static str {
        match self {
            Self::BrandWindowPin => "topbar-brand-pin-btn",
            Self::SequentialQueue => "topbar-queue-record-btn",
            Self::ScreenColorPicker => "topbar-color-picker-btn",
            Self::LanQuickDrop => "topbar-lan-drop-btn",
            Self::GroupFilter => "filter-group-dropdown-btn",
            Self::BatchManage => "topbar-batch-manage-btn",
            Self::CompactToggle => "btn-compact",
            Self::Settings => "btn-settings",
            Self::ClosePanel => "btn-close",
        }
    }
}

/// Snapshot of dynamic panel state that determines context-aware topbar tooltip text and badges.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct TopbarTooltipContext {
    pub window_pinned: bool,
    pub queue_recording: bool,
    pub queue_pending_count: usize,
    pub batch_mode_active: bool,
    pub slim_visual: bool,
    pub has_update_badge: bool,
    pub primary_is_command: bool,
}

/// Resolved localized label and optional keyboard shortcut badge for a toolbar hover tooltip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TopbarTooltipSpec {
    pub label: String,
    pub shortcut: Option<String>,
}

/// Pure resolver mapping each icon-only topbar button and dynamic panel state to its localized
/// hover tooltip label and optional SSOT shortcut badge.
pub(super) fn resolve_topbar_tooltip_spec(
    button: TopbarIconButton,
    ctx: TopbarTooltipContext,
) -> TopbarTooltipSpec {
    match button {
        TopbarIconButton::BrandWindowPin => TopbarTooltipSpec {
            label: if ctx.window_pinned {
                crate::t!("topbar.tooltip_unpin_window").into_owned()
            } else {
                crate::t!("topbar.tooltip_pin_window").into_owned()
            },
            shortcut: None,
        },
        TopbarIconButton::SequentialQueue => TopbarTooltipSpec {
            label: if ctx.queue_recording {
                crate::t!("topbar.tooltip_queue_stop").into_owned()
            } else if ctx.queue_pending_count > 0 {
                crate::t!(
                    "topbar.tooltip_queue_pending",
                    count = ctx.queue_pending_count
                )
                .into_owned()
            } else {
                crate::t!("topbar.tooltip_queue_start").into_owned()
            },
            shortcut: None,
        },
        TopbarIconButton::ScreenColorPicker => TopbarTooltipSpec {
            label: crate::t!("color_picker.topbar_tooltip").into_owned(),
            shortcut: None,
        },
        TopbarIconButton::LanQuickDrop => TopbarTooltipSpec {
            label: crate::t!("lan_drop.topbar_tooltip").into_owned(),
            shortcut: None,
        },
        TopbarIconButton::GroupFilter => TopbarTooltipSpec {
            label: crate::t!("topbar.group_filter_title").into_owned(),
            shortcut: Some(
                ShortcutAction::ToggleGroupFilter
                    .cheatsheet_label(ctx.primary_is_command)
                    .to_owned(),
            ),
        },
        TopbarIconButton::BatchManage => TopbarTooltipSpec {
            label: if ctx.batch_mode_active {
                crate::t!("topbar.tooltip_batch_exit").into_owned()
            } else {
                crate::t!("multi_select.manage_mode").into_owned()
            },
            shortcut: ctx.batch_mode_active.then(|| {
                ShortcutAction::HideOrClearSearch
                    .cheatsheet_label(ctx.primary_is_command)
                    .to_owned()
            }),
        },
        TopbarIconButton::CompactToggle => TopbarTooltipSpec {
            label: if ctx.slim_visual {
                crate::t!("topbar.tooltip_expand_dual").into_owned()
            } else {
                crate::t!("topbar.tooltip_switch_slim").into_owned()
            },
            shortcut: Some(
                ShortcutAction::ToggleCompactMode
                    .cheatsheet_label(ctx.primary_is_command)
                    .to_owned(),
            ),
        },
        TopbarIconButton::Settings => TopbarTooltipSpec {
            label: if ctx.has_update_badge {
                crate::t!("topbar.tooltip_settings_update").into_owned()
            } else {
                crate::t!("topbar.settings").into_owned()
            },
            shortcut: None,
        },
        TopbarIconButton::ClosePanel => TopbarTooltipSpec {
            label: crate::t!("topbar.tooltip_close_panel").into_owned(),
            shortcut: Some(
                ShortcutAction::HideOrClearSearch
                    .cheatsheet_label(ctx.primary_is_command)
                    .to_owned(),
            ),
        },
    }
}

/// Attaches a non-blocking, theme-synced hover tooltip to any stateful toolbar control without
/// interfering with blind-drag click guards or passive-overlay pointer clicks.
pub(super) fn attach_topbar_tooltip<E: StatefulInteractiveElement>(
    el: E,
    spec: TopbarTooltipSpec,
    ui_scale: f32,
    palette: &ThemePalette,
) -> E {
    let label: SharedString = spec.label.into();
    let shortcut: Option<SharedString> = spec.shortcut.map(Into::into);
    let palette = palette.clone();
    el.tooltip_show_delay(COMPACT_TOOLTIP_SHOW_DELAY)
        .tooltip(move |_, cx| {
            build_compact_tooltip(
                label.clone(),
                shortcut.clone(),
                ui_scale,
                palette.clone(),
                cx,
            )
        })
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn property_all_nine_topbar_icon_buttons_produce_non_empty_bilingual_tooltips_across_every_state()
     {
        let prev_locale = crate::i18n::current_locale();
        let mut unique_ids = HashSet::new();
        for btn in TopbarIconButton::ALL {
            assert!(
                unique_ids.insert(btn.element_id()),
                "duplicate topbar element id: {}",
                btn.element_id()
            );
        }
        assert_eq!(unique_ids.len(), 9);

        for locale in ["zh-CN", "en-US"] {
            crate::i18n::set_locale(locale);
            for window_pinned in [false, true] {
                for queue_recording in [false, true] {
                    for queue_pending_count in [0usize, 3usize] {
                        for batch_mode_active in [false, true] {
                            for slim_visual in [false, true] {
                                for has_update_badge in [false, true] {
                                    for primary_is_command in [false, true] {
                                        let ctx = TopbarTooltipContext {
                                            window_pinned,
                                            queue_recording,
                                            queue_pending_count,
                                            batch_mode_active,
                                            slim_visual,
                                            has_update_badge,
                                            primary_is_command,
                                        };
                                        for btn in TopbarIconButton::ALL {
                                            let spec = resolve_topbar_tooltip_spec(btn, ctx);
                                            assert!(
                                                !spec.label.trim().is_empty(),
                                                "empty tooltip for {btn:?} in {locale}"
                                            );
                                            assert!(
                                                !spec.label.contains("%{"),
                                                "unexpanded interpolation in tooltip `{}` for {btn:?}",
                                                spec.label
                                            );
                                            assert!(
                                                !spec.label.starts_with("topbar.")
                                                    && !spec.label.starts_with("color_picker.")
                                                    && !spec.label.starts_with("lan_drop.")
                                                    && !spec.label.starts_with("multi_select."),
                                                "unresolved i18n key `{}` for {btn:?}",
                                                spec.label
                                            );
                                            if let Some(sc) = spec.shortcut.as_deref() {
                                                assert!(!sc.trim().is_empty());
                                                if primary_is_command {
                                                    assert!(!sc.contains("Ctrl+"));
                                                } else {
                                                    assert!(!sc.contains('⌘'));
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        crate::i18n::set_locale(prev_locale);
    }

    #[test]
    fn counterexample_topbar_dynamic_tooltips_reflect_pin_queue_batch_compact_and_update_states() {
        let prev_locale = crate::i18n::current_locale();
        for locale in ["zh-CN", "en-US"] {
            crate::i18n::set_locale(locale);

            let base = TopbarTooltipContext::default();
            let pinned = TopbarTooltipContext {
                window_pinned: true,
                ..base
            };
            assert_ne!(
                resolve_topbar_tooltip_spec(TopbarIconButton::BrandWindowPin, base).label,
                resolve_topbar_tooltip_spec(TopbarIconButton::BrandWindowPin, pinned).label
            );

            let queue_idle = resolve_topbar_tooltip_spec(TopbarIconButton::SequentialQueue, base);
            let queue_rec = resolve_topbar_tooltip_spec(
                TopbarIconButton::SequentialQueue,
                TopbarTooltipContext {
                    queue_recording: true,
                    ..base
                },
            );
            let queue_pending = resolve_topbar_tooltip_spec(
                TopbarIconButton::SequentialQueue,
                TopbarTooltipContext {
                    queue_pending_count: 4,
                    ..base
                },
            );
            assert_ne!(queue_idle.label, queue_rec.label);
            assert_ne!(queue_idle.label, queue_pending.label);
            assert!(queue_pending.label.contains('4'));

            let batch_off = resolve_topbar_tooltip_spec(TopbarIconButton::BatchManage, base);
            let batch_on = resolve_topbar_tooltip_spec(
                TopbarIconButton::BatchManage,
                TopbarTooltipContext {
                    batch_mode_active: true,
                    ..base
                },
            );
            assert_ne!(batch_off.label, batch_on.label);
            assert_eq!(batch_off.shortcut, None);
            assert_eq!(batch_on.shortcut.as_deref(), Some("Esc"));

            let dual = resolve_topbar_tooltip_spec(TopbarIconButton::CompactToggle, base);
            let slim = resolve_topbar_tooltip_spec(
                TopbarIconButton::CompactToggle,
                TopbarTooltipContext {
                    slim_visual: true,
                    primary_is_command: true,
                    ..base
                },
            );
            assert_ne!(dual.label, slim.label);
            assert_eq!(dual.shortcut.as_deref(), Some("Ctrl+\\"));
            assert_eq!(slim.shortcut.as_deref(), Some("⌘\\"));

            let settings_plain = resolve_topbar_tooltip_spec(TopbarIconButton::Settings, base);
            let settings_upd = resolve_topbar_tooltip_spec(
                TopbarIconButton::Settings,
                TopbarTooltipContext {
                    has_update_badge: true,
                    ..base
                },
            );
            assert_ne!(settings_plain.label, settings_upd.label);

            let group_win = resolve_topbar_tooltip_spec(TopbarIconButton::GroupFilter, base);
            let group_mac = resolve_topbar_tooltip_spec(
                TopbarIconButton::GroupFilter,
                TopbarTooltipContext {
                    primary_is_command: true,
                    ..base
                },
            );
            assert_eq!(group_win.shortcut.as_deref(), Some("Ctrl+K"));
            assert_eq!(group_mac.shortcut.as_deref(), Some("⌘K"));

            let close = resolve_topbar_tooltip_spec(TopbarIconButton::ClosePanel, base);
            assert_eq!(close.shortcut.as_deref(), Some("Esc"));
        }
        crate::i18n::set_locale(prev_locale);
    }
}
