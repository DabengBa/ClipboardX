//! Tooltip catalog, dynamic state resolver, and GPUI attachment helper for the icon-only
//! top-toolbar controls in the main history panel.

use cbx_model::ShortcutAction;
use cbx_ui_primitives::{COMPACT_TOOLTIP_SHOW_DELAY, ThemePalette, build_compact_tooltip};
use gpui_kit::{SharedString, StatefulInteractiveElement};

/// Exhaustive catalog of icon-only buttons rendered in the main panel top toolbar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum TopbarIconButton {
    BrandWindowPin,
    Toolbox,
    CompactToggle,
    Settings,
    ClosePanel,
}

impl TopbarIconButton {
    #[cfg(test)]
    pub(super) const ALL: [Self; 5] = [
        Self::BrandWindowPin,
        Self::Toolbox,
        Self::CompactToggle,
        Self::Settings,
        Self::ClosePanel,
    ];

    /// Stable GPUI element ID and debug selector matching the rendered toolbar control.
    #[cfg(test)]
    pub(super) const fn element_id(self) -> &'static str {
        match self {
            Self::BrandWindowPin => "topbar-brand-pin-btn",
            Self::Toolbox => "topbar-toolbox-btn",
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
    pub toolbox_open: bool,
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
        TopbarIconButton::Toolbox => TopbarTooltipSpec {
            label: if ctx.toolbox_open {
                crate::t!("toolbox.tooltip_close").into_owned()
            } else {
                crate::t!("toolbox.title").into_owned()
            },
            shortcut: None,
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
    fn property_all_topbar_icon_buttons_produce_non_empty_bilingual_tooltips_across_every_state() {
        let prev_locale = crate::i18n::current_locale();
        let mut unique_ids = HashSet::new();
        for btn in TopbarIconButton::ALL {
            assert!(
                unique_ids.insert(btn.element_id()),
                "duplicate topbar element id: {}",
                btn.element_id()
            );
        }
        assert_eq!(unique_ids.len(), 5);

        for locale in ["zh-CN", "en-US"] {
            crate::i18n::set_locale(locale);
            for window_pinned in [false, true] {
                for toolbox_open in [false, true] {
                    for slim_visual in [false, true] {
                        for has_update_badge in [false, true] {
                            for primary_is_command in [false, true] {
                                let ctx = TopbarTooltipContext {
                                    window_pinned,
                                    toolbox_open,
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
                                            && !spec.label.starts_with("toolbox."),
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
        crate::i18n::set_locale(prev_locale);
    }

    #[test]
    fn counterexample_topbar_dynamic_tooltips_reflect_pin_toolbox_compact_and_update_states() {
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

            let tb_closed = resolve_topbar_tooltip_spec(TopbarIconButton::Toolbox, base);
            let tb_open = resolve_topbar_tooltip_spec(
                TopbarIconButton::Toolbox,
                TopbarTooltipContext {
                    toolbox_open: true,
                    ..base
                },
            );
            assert_ne!(tb_closed.label, tb_open.label);

            let slim = TopbarTooltipContext {
                slim_visual: true,
                ..base
            };
            assert_ne!(
                resolve_topbar_tooltip_spec(TopbarIconButton::CompactToggle, base).label,
                resolve_topbar_tooltip_spec(TopbarIconButton::CompactToggle, slim).label
            );

            let upd = TopbarTooltipContext {
                has_update_badge: true,
                ..base
            };
            assert_ne!(
                resolve_topbar_tooltip_spec(TopbarIconButton::Settings, base).label,
                resolve_topbar_tooltip_spec(TopbarIconButton::Settings, upd).label
            );
        }
        crate::i18n::set_locale(prev_locale);
    }
}
