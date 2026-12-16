//! Local data storage directory inspection, provenance badge rendering, native folder picker,
//! pre-flight validation, confirmation dialogs, and restore-default actions for `SettingsView`.

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use cbx_engine::{
    DataDirSource, PlannedStorageSwitch, StorageSwitchMode, StorageSwitchValidationError,
    inspect_and_plan_storage_switch, plan_restore_default_storage,
};
use cbx_model::{ClipboardPayload, LayoutSpec};
use cbx_ui_primitives::{ThemePalette, mono_font_family};
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, Context, FontWeight, Hsla, PathPromptOptions, SharedString, div, px};

use super::SettingsView;
use super::shared::{bento_subcard, card_action_btn, spx, tone_badge};
use super::storage::format_storage_bytes;

pub(super) fn localized_source_badge(
    source: DataDirSource,
    palette: &ThemePalette,
) -> (String, Hsla, Hsla) {
    match source {
        DataDirSource::OsDefault => (
            crate::t!("settings.storage.source_badge_default").into_owned(),
            palette.bg_control_secondary,
            palette.text_secondary,
        ),
        DataDirSource::CustomPointer => (
            crate::t!("settings.storage.source_badge_custom").into_owned(),
            palette.accent_blue_soft,
            palette.accent_blue,
        ),
        DataDirSource::Portable => (
            crate::t!("settings.storage.source_badge_portable").into_owned(),
            palette.accent_green_soft,
            palette.accent_green_ink,
        ),
        DataDirSource::CliArg => (
            crate::t!("settings.storage.source_badge_cli").into_owned(),
            palette.accent_amber_soft,
            palette.accent_amber_ink,
        ),
        DataDirSource::EnvVar => (
            crate::t!("settings.storage.source_badge_env").into_owned(),
            palette.accent_amber_soft,
            palette.accent_amber_ink,
        ),
    }
}

fn localized_source_subtitle(source: DataDirSource) -> String {
    match source {
        DataDirSource::OsDefault => "history.db · vault.db · blobs · logs".to_owned(),
        DataDirSource::CustomPointer => {
            crate::t!("settings.storage.data_dir_sub_custom").into_owned()
        }
        DataDirSource::Portable => crate::t!("settings.storage.data_dir_sub_portable").into_owned(),
        DataDirSource::CliArg | DataDirSource::EnvVar => {
            crate::t!("settings.storage.data_dir_sub_override").into_owned()
        }
    }
}

pub(super) fn format_validation_error(err: &StorageSwitchValidationError) -> String {
    match err {
        StorageSwitchValidationError::ExternallyLocked => {
            crate::t!("settings.storage.dir_err_locked").into_owned()
        }
        StorageSwitchValidationError::EmptyTargetPath
        | StorageSwitchValidationError::TargetIsFile => {
            crate::t!("settings.storage.dir_err_not_dir").into_owned()
        }
        StorageSwitchValidationError::SameDirectory => {
            crate::t!("settings.storage.dir_err_same").into_owned()
        }
        StorageSwitchValidationError::TargetInsideCurrent => {
            crate::t!("settings.storage.dir_err_nested_child").into_owned()
        }
        StorageSwitchValidationError::CurrentInsideTarget => {
            crate::t!("settings.storage.dir_err_nested_parent").into_owned()
        }
        StorageSwitchValidationError::NotWritable(reason) => {
            crate::t!("settings.storage.dir_err_not_writable", error = reason).into_owned()
        }
    }
}

pub(super) fn format_switch_confirmation_dialog(
    plan: &PlannedStorageSwitch,
) -> (String, String, String) {
    let from = plan.from_dir.display().to_string();
    let to = plan.to_dir.display().to_string();
    if plan.target_is_default && plan.mode == StorageSwitchMode::MigrateCurrent {
        let title = crate::t!("settings.storage.confirm_restore_title").into_owned();
        let msg =
            crate::t!("settings.storage.confirm_restore_msg", from = from, to = to).into_owned();
        let action = crate::t!("settings.storage.confirm_restore_action").into_owned();
        (title, msg, action)
    } else {
        match plan.mode {
            StorageSwitchMode::MigrateCurrent => {
                let size = format_storage_bytes(plan.estimated_bytes);
                let title = crate::t!("settings.storage.confirm_migrate_title").into_owned();
                let msg = crate::t!(
                    "settings.storage.confirm_migrate_msg",
                    size = size,
                    from = from,
                    to = to
                )
                .into_owned();
                let action = crate::t!("settings.storage.confirm_migrate_action").into_owned();
                (title, msg, action)
            }
            StorageSwitchMode::AttachExisting => {
                let title = crate::t!("settings.storage.confirm_attach_title").into_owned();
                let msg = crate::t!("settings.storage.confirm_attach_msg", to = to).into_owned();
                let action = crate::t!("settings.storage.confirm_attach_action").into_owned();
                (title, msg, action)
            }
        }
    }
}

impl SettingsView {
    pub(super) fn open_storage_dir_picker(&mut self, cx: &mut Context<'_, Self>) {
        let modal_guard = self.runtime.enter_modal_dialog();
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(SharedString::from(
                crate::t!("settings.storage.choose_data_dir_prompt").into_owned(),
            )),
        });
        let paths_snapshot = self.runtime.app_paths_snapshot();
        let system = Arc::clone(&self.runtime.platform.system);

        cx.spawn(async move |this, cx| {
            let _modal_guard = modal_guard;
            let Ok(Ok(Some(selected))) = rx.await else {
                return;
            };
            let Some(candidate_dir) = selected.into_iter().next() else {
                return;
            };
            Self::validate_confirm_and_stage_switch(
                this,
                paths_snapshot,
                candidate_dir,
                false,
                system,
                cx,
            )
            .await;
        })
        .detach();
    }

    pub(super) fn trigger_restore_default_storage_dir(&mut self, cx: &mut Context<'_, Self>) {
        let modal_guard = self.runtime.enter_modal_dialog();
        let paths_snapshot = self.runtime.app_paths_snapshot();
        let target_default = paths_snapshot.bootstrap_dir.clone();
        let system = Arc::clone(&self.runtime.platform.system);

        cx.spawn(async move |this, cx| {
            let _modal_guard = modal_guard;
            Self::validate_confirm_and_stage_switch(
                this,
                paths_snapshot,
                target_default,
                true,
                system,
                cx,
            )
            .await;
        })
        .detach();
    }

    async fn validate_confirm_and_stage_switch(
        this: gpui_kit::WeakEntity<Self>,
        paths_snapshot: cbx_engine::AppPaths,
        candidate_dir: PathBuf,
        restore_default: bool,
        system: Arc<dyn cbx_platform_shared::SystemBackend>,
        cx: &mut gpui_kit::AsyncApp,
    ) {
        let plan_res = cx
            .background_executor()
            .spawn(async move {
                if restore_default {
                    plan_restore_default_storage(&paths_snapshot)
                } else {
                    inspect_and_plan_storage_switch(&paths_snapshot, &candidate_dir)
                }
            })
            .await;

        let plan = match plan_res {
            Ok(plan) => plan,
            Err(err) => {
                let msg = format_validation_error(&err);
                let _ = this.update(cx, |view, cx| {
                    view.set_storage_feedback(msg, true, false, cx);
                });
                return;
            }
        };

        let (title, message, confirm_label) = format_switch_confirmation_dialog(&plan);
        let confirmed = cx
            .background_executor()
            .spawn(
                async move { system.show_native_confirm_dialog(&title, &message, &confirm_label) },
            )
            .await;

        match confirmed {
            Ok(true) => {
                let _ = this.update(cx, |view, cx| {
                    if let Err(err) = view.runtime.stage_storage_switch_and_relaunch(&plan) {
                        view.set_storage_feedback(err.to_string(), true, false, cx);
                    }
                });
            }
            Ok(false) => {}
            Err(err) => {
                let _ = this.update(cx, |view, cx| {
                    view.set_storage_feedback(err.to_string(), true, false, cx);
                });
            }
        }
    }

    pub(super) fn render_data_dir_card(
        &self,
        ui_scale: f32,
        bold_weight: FontWeight,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let s = ui_scale;
        let source = self.runtime.data_dir_source();
        let data_dir_str = self.runtime.data_dir().to_string_lossy().into_owned();
        let dir_for_copy = data_dir_str.clone();
        let dir_for_open = data_dir_str.clone();
        let rt_copy = Rc::clone(&self.runtime);
        let rt_open = Rc::clone(&self.runtime);

        let (badge_label, badge_bg, badge_fg) = localized_source_badge(source, palette);
        let subtitle = localized_source_subtitle(source);
        let can_customize = !source.is_externally_locked();
        let can_restore_default = source.is_custom_pointer();

        bento_subcard(
            10.0,
            12.0,
            8.0,
            LayoutSpec::SETTINGS_CARD_RADIUS,
            s,
            palette,
        )
        .id("settings-data-dir-card")
        .debug_selector(|| "settings-data-dir-card".to_owned())
        .child(
            div()
                .w_full()
                .flex()
                .items_start()
                .justify_between()
                .gap(px(spx(s, 8.0)))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(spx(s, 2.0)))
                        .child(
                            div()
                                .font_family(mono_font_family())
                                .text_size(px(spx(s, 10.2)))
                                .line_height(px(spx(s, 14.0)))
                                .font_weight(bold_weight)
                                .text_color(palette.text_primary)
                                .truncate()
                                .child(data_dir_str),
                        )
                        .child(
                            div()
                                .text_size(px(spx(s, 9.0)))
                                .line_height(px(spx(s, 12.5)))
                                .text_color(palette.text_muted)
                                .child(subtitle),
                        ),
                )
                .child(
                    tone_badge(badge_label, badge_bg, badge_fg, 8.8, bold_weight, s)
                        .id("settings-data-dir-source-badge")
                        .debug_selector(|| "settings-data-dir-source-badge".to_owned()),
                ),
        )
        .child(
            div()
                .w_full()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(spx(s, 6.0)))
                .when(can_customize, |row| {
                    row.child(card_action_btn(
                        "settings-change-data-dir",
                        &crate::t!("settings.storage.change_dir_btn"),
                        25.0,
                        9.5,
                        9.0,
                        palette.accent_blue_soft,
                        palette.accent_blue,
                        bold_weight,
                        false,
                        false,
                        s,
                        cx.listener(|this, _, _, cx| {
                            this.open_storage_dir_picker(cx);
                        }),
                    ))
                })
                .when(can_restore_default, |row| {
                    row.child(card_action_btn(
                        "settings-restore-default-data-dir",
                        &crate::t!("settings.storage.restore_default_dir_btn"),
                        25.0,
                        8.5,
                        9.0,
                        palette.bg_control_secondary,
                        palette.text_secondary,
                        FontWeight::MEDIUM,
                        false,
                        false,
                        s,
                        cx.listener(|this, _, _, cx| {
                            this.trigger_restore_default_storage_dir(cx);
                        }),
                    ))
                })
                .child(card_action_btn(
                    "settings-open-data-dir",
                    &crate::t!("settings.storage.open_dir_btn"),
                    25.0,
                    9.0,
                    9.0,
                    if can_customize {
                        palette.bg_control_secondary
                    } else {
                        palette.accent_blue_soft
                    },
                    if can_customize {
                        palette.text_secondary
                    } else {
                        palette.accent_blue
                    },
                    if can_customize {
                        FontWeight::MEDIUM
                    } else {
                        bold_weight
                    },
                    false,
                    false,
                    s,
                    cx.listener(move |this, _, _, cx| {
                        match rt_open.platform.system.reveal_file_in_os(&dir_for_open) {
                            Ok(()) => {
                                let msg = crate::t!("settings.storage.opened_data_dir_toast")
                                    .into_owned();
                                this.show_feedback_toast(msg, false, cx);
                            }
                            Err(err) => {
                                let msg = crate::t!(
                                    "settings.storage.open_dir_err",
                                    error = err.to_string()
                                )
                                .into_owned();
                                this.set_storage_feedback(msg, true, false, cx);
                            }
                        }
                    }),
                ))
                .child(card_action_btn(
                    "settings-copy-data-dir",
                    &crate::t!("settings.storage.copy_path_btn"),
                    25.0,
                    8.5,
                    9.0,
                    palette.bg_control_secondary,
                    palette.text_secondary,
                    FontWeight::MEDIUM,
                    false,
                    false,
                    s,
                    cx.listener(move |this, _, _, cx| {
                        let payload = ClipboardPayload::Text {
                            plain: dir_for_copy.clone(),
                        };
                        let _ = rt_copy.write_clipboard_with_copy_cue(&payload);
                        let msg = crate::t!("settings.storage.path_copied_msg").into_owned();
                        this.set_storage_feedback(msg, false, false, cx);
                    }),
                )),
        )
        .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confirmation_dialogs_cover_migrate_attach_and_restore_modes() {
        crate::i18n::set_locale("zh-CN");

        let migrate_plan = PlannedStorageSwitch {
            from_dir: PathBuf::from(r"C:\Users\Alice\AppData\Local\ClipboardX"),
            to_dir: PathBuf::from(r"D:\ClipboardXData"),
            target_is_default: false,
            mode: StorageSwitchMode::MigrateCurrent,
            estimated_bytes: 10 * 1024 * 1024,
        };
        let (title, msg, action) = format_switch_confirmation_dialog(&migrate_plan);
        assert!(title.contains("迁移"));
        assert!(msg.contains("D:\\ClipboardXData"));
        assert!(msg.contains("10.0 MB"));
        assert!(!action.is_empty());

        let attach_plan = PlannedStorageSwitch {
            from_dir: PathBuf::from(r"C:\Users\Alice\AppData\Local\ClipboardX"),
            to_dir: PathBuf::from(r"E:\ExistingClips"),
            target_is_default: false,
            mode: StorageSwitchMode::AttachExisting,
            estimated_bytes: 0,
        };
        let (a_title, a_msg, _) = format_switch_confirmation_dialog(&attach_plan);
        assert!(a_title.contains("已有"));
        assert!(a_msg.contains("E:\\ExistingClips"));

        let restore_plan = PlannedStorageSwitch {
            from_dir: PathBuf::from(r"D:\ClipboardXData"),
            to_dir: PathBuf::from(r"C:\Users\Alice\AppData\Local\ClipboardX"),
            target_is_default: true,
            mode: StorageSwitchMode::MigrateCurrent,
            estimated_bytes: 2048,
        };
        let (r_title, r_msg, _) = format_switch_confirmation_dialog(&restore_plan);
        assert!(r_title.contains("默认"));
        assert!(r_msg.contains("D:\\ClipboardXData"));
    }

    #[test]
    fn validation_error_messages_translate_all_error_variants() {
        crate::i18n::set_locale("en-US");
        for err in [
            StorageSwitchValidationError::ExternallyLocked,
            StorageSwitchValidationError::EmptyTargetPath,
            StorageSwitchValidationError::SameDirectory,
            StorageSwitchValidationError::TargetInsideCurrent,
            StorageSwitchValidationError::CurrentInsideTarget,
            StorageSwitchValidationError::TargetIsFile,
            StorageSwitchValidationError::NotWritable("access denied".to_owned()),
        ] {
            let msg = format_validation_error(&err);
            assert!(!msg.is_empty());
            assert!(!msg.starts_with("settings.storage."));
        }
        crate::i18n::set_locale("zh-CN");
    }

    #[gpui_kit::test]
    fn headless_storage_data_dir_card_renders_actions_by_data_dir_source(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::cell::RefCell;

        use cbx_engine::AppPaths;
        use cbx_model::SettingsTab;
        use gpui_kit::{AppContext, Styled, VisualTestContext, px, size};

        use crate::headless_ui_tests::{IsolatedTestDir, acquire_headless_ui_test_lock};
        use crate::runtime::AppRuntime;

        let _lock = acquire_headless_ui_test_lock();
        cx.update(gpui_kit::init);

        for (source, expect_change, expect_restore) in [
            (DataDirSource::OsDefault, true, false),
            (DataDirSource::CustomPointer, true, true),
            (DataDirSource::Portable, false, false),
        ] {
            let dir = IsolatedTestDir::new("storage_dir_card");
            let root = dir.path();
            let paths = AppPaths::from_root_with_meta(root.clone(), root, source);
            let rt_res = AppRuntime::new_for_headless_ui_test_with_paths(paths);
            assert!(
                rt_res.is_ok(),
                "failed to bootstrap headless runtime for {source:?}"
            );
            let Some(runtime) = rt_res.ok() else {
                return;
            };

            let view_slot: Rc<RefCell<Option<gpui_kit::Entity<SettingsView>>>> =
                Rc::new(RefCell::new(None));
            let view_capture = Rc::clone(&view_slot);
            let rt = Rc::clone(&runtime);
            let handle = cx.open_window(size(px(860.0), px(640.0)), move |window, cx| {
                let view = cx.new(|cx| {
                    let mut v = SettingsView::new(rt, Rc::new(|_, _| {}), window, cx);
                    v.select_tab(SettingsTab::StorageBackup, cx);
                    v
                });
                *view_capture.borrow_mut() = Some(view.clone());
                gpui_kit::base::Root::new(view, window, cx).bg(gpui_kit::transparent_black())
            });

            let mut vcx = VisualTestContext::from_window(handle.into(), cx);
            vcx.update(|window, cx| {
                let _ = window.draw(cx);
            });
            vcx.run_until_parked();

            assert!(vcx.debug_bounds("settings-data-dir-card").is_some());
            assert!(vcx.debug_bounds("settings-data-dir-source-badge").is_some());
            assert_eq!(
                vcx.debug_bounds("settings-change-data-dir").is_some(),
                expect_change,
                "unexpected change-dir button visibility for {source:?}"
            );
            assert_eq!(
                vcx.debug_bounds("settings-restore-default-data-dir")
                    .is_some(),
                expect_restore,
                "unexpected restore-default button visibility for {source:?}"
            );
            assert!(vcx.debug_bounds("settings-open-data-dir").is_some());
            assert!(vcx.debug_bounds("settings-copy-data-dir").is_some());

            runtime.shutdown_gracefully();
            runtime.engine.shutdown();
        }
    }
}
