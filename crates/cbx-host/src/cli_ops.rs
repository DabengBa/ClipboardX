//! Headless one-shot CLI flows (`--check-update-once`, `--sync-webdav-once`) that run without
//! initializing GPUI or touching the resident desktop shell.

use std::io::Write;
use std::process::ExitCode;

use cbx_config::{AppPaths, ConfigStore};
use cbx_domain::UpdateClient;
use cbx_updater::GitHubUpdateClient;

use crate::platform_bundle::global_platform_bundle;

/// Checks the configured update channel once, persisting or clearing the pending update marker
/// while failing closed on uninitialized data directories or unreadable configuration.
pub fn run_check_update_once() -> ExitCode {
    let Ok(paths) = AppPaths::resolve_default() else {
        return ExitCode::FAILURE;
    };
    let caps = global_platform_bundle().capabilities();
    let cfg =
        match ConfigStore::new(paths.config_path).load_existing_readonly_for_os(caps.os_kind()) {
            Ok(Some(cfg)) => cfg,
            // Uninitialized data directory or unreadable/corrupt config MUST fail closed without
            // writing default files or initiating outbound GitHub network requests.
            Ok(None) => return ExitCode::SUCCESS,
            Err(_) => return ExitCode::FAILURE,
        };
    if !cfg.local.background_auto_update {
        crate::runtime::save_or_clear_pending_update(&paths.data_dir, None);
        return ExitCode::SUCCESS;
    }
    let client = GitHubUpdateClient::new(env!("CARGO_PKG_VERSION"));
    match client.check_latest(cfg.local.update_channel) {
        Ok(Some(info)) => {
            let clean_found = info.version.trim().trim_start_matches(['v', 'V']);
            let is_ignored = cfg
                .local
                .ignored_update_version
                .as_deref()
                .is_some_and(|ign| {
                    ign.trim()
                        .trim_start_matches(['v', 'V'])
                        .eq_ignore_ascii_case(clean_found)
                });
            if is_ignored {
                crate::runtime::save_or_clear_pending_update(&paths.data_dir, None);
            } else {
                crate::runtime::save_or_clear_pending_update(&paths.data_dir, Some(&info));
            }
            ExitCode::SUCCESS
        }
        Ok(None) => {
            crate::runtime::save_or_clear_pending_update(&paths.data_dir, None);
            ExitCode::SUCCESS
        }
        Err(_) => ExitCode::FAILURE,
    }
}

/// Runs a single headless E2EE WebDAV synchronization cycle and prints a concise status summary.
pub fn run_sync_webdav_once(cli_args: &[String]) -> ExitCode {
    with_sync_root(AppPaths::resolve_default, |paths| {
        sync_in_root(cli_args, paths)
    })
}

fn with_sync_root(
    mut resolve: impl FnMut() -> Result<AppPaths, cbx_domain::ClipboardXError>,
    run: impl FnOnce(AppPaths) -> ExitCode,
) -> ExitCode {
    let Ok(paths) = resolve() else {
        return ExitCode::FAILURE;
    };
    // The early CLI path bypasses GUI startup. Share its data-root lock through actor
    // shutdown and status persistence, and reject a pointer switched during acquisition.
    let Some(_owner) = cbx_updater::try_acquire_update_session_lock(&paths.data_dir) else {
        let _ = writeln!(
            std::io::stderr(),
            "status=failed reason=storage_unavailable"
        );
        return ExitCode::FAILURE;
    };
    if !resolve().is_ok_and(|current| current.data_dir == paths.data_dir) {
        let _ = writeln!(std::io::stderr(), "status=failed reason=storage_changed");
        return ExitCode::FAILURE;
    }
    run(paths)
}

fn sync_in_root(cli_args: &[String], paths: AppPaths) -> ExitCode {
    let platform = global_platform_bundle();
    let caps = platform.capabilities();
    let Ok(mut cfg) =
        ConfigStore::new(paths.config_path.clone()).load_or_default_for_os(caps.os_kind())
    else {
        return ExitCode::FAILURE;
    };
    cfg.normalize_legacy_fields();
    let trigger = parse_sync_trigger(cli_args);
    let direction = parse_sync_direction(cli_args);
    match crate::host::storage_worker::run_webdav_sync_once_headless(
        &paths, &cfg, &caps, trigger, direction,
    ) {
        Ok(Some(report)) => {
            let line = format_sync_cli_summary(report);
            let _ = writeln!(std::io::stdout(), "{line}");
            ExitCode::SUCCESS
        }
        Ok(None) => {
            let _ = writeln!(std::io::stdout(), "pulled=0 status=complete has_more=false");
            ExitCode::SUCCESS
        }
        Err(cbx_sync::SyncError::RateLimited {
            retry_after_secs, ..
        }) => {
            let _ = writeln!(
                std::io::stdout(),
                "status=failed retry_after={retry_after_secs}"
            );
            ExitCode::FAILURE
        }
        Err(
            err @ (cbx_sync::SyncError::CredentialsAbsent
            | cbx_sync::SyncError::CredentialsUnreadable),
        ) => {
            let _ = writeln!(std::io::stderr(), "status=failed {err}");
            ExitCode::FAILURE
        }
        Err(cbx_sync::SyncError::PayloadBudgetExceeded {
            estimated_bytes,
            max_bytes,
        }) => {
            let _ = writeln!(
                std::io::stderr(),
                "status=failed reason=payload_budget_exceeded estimated_bytes={estimated_bytes} max_bytes={max_bytes}"
            );
            ExitCode::FAILURE
        }
        Err(err) => {
            let _ = writeln!(
                std::io::stderr(),
                "status={}",
                err.completion_status().as_str()
            );
            ExitCode::FAILURE
        }
    }
}

/// Formats a single-line machine-readable summary for `--sync-webdav-once` preserving `pulled=`
/// while surfacing completion status and pending continuation flags.
pub fn format_sync_cli_summary(report: cbx_domain::SyncRunReport) -> String {
    format!(
        "pulled={} pushed={} status={} has_more={} replay_remaining={}",
        report.pulled_events,
        report.pushed_events,
        report.status.as_str(),
        report.has_more_pending,
        report.replay_remaining
    )
}

fn parse_sync_trigger(cli_args: &[String]) -> cbx_domain::WebDavSyncTrigger {
    cli_args
        .iter()
        .find_map(|arg| arg.strip_prefix("--sync-trigger="))
        .map(|raw| match raw.trim() {
            "mutation" => cbx_domain::WebDavSyncTrigger::AutoMutation,
            "summon" => cbx_domain::WebDavSyncTrigger::PanelSummon,
            _ => cbx_domain::WebDavSyncTrigger::AutoPeriodic,
        })
        .unwrap_or(cbx_domain::WebDavSyncTrigger::AutoPeriodic)
}

fn parse_sync_direction(cli_args: &[String]) -> cbx_domain::SyncDirection {
    cli_args
        .iter()
        .find_map(|arg| arg.strip_prefix("--sync-direction="))
        .map(|raw| match raw.trim() {
            "push" => cbx_domain::SyncDirection::PushOnly,
            "pull" => cbx_domain::SyncDirection::PullOnly,
            _ => cbx_domain::SyncDirection::Bidirectional,
        })
        .unwrap_or(cbx_domain::SyncDirection::Bidirectional)
}

#[cfg(test)]
mod tests {
    use super::{format_sync_cli_summary, parse_sync_direction, parse_sync_trigger};
    use cbx_domain::{SyncCompletionStatus, SyncDirection, SyncRunReport, WebDavSyncTrigger};

    #[test]
    fn sync_cli_refuses_an_owned_or_relocated_root_and_releases_after_failure() {
        use super::{AppPaths, ExitCode, with_sync_root};
        use crate::test_support::IsolatedTestDir;
        use cbx_updater::try_acquire_update_session_lock;

        let dir = IsolatedTestDir::new("sync_cli_root");
        let root = dir.path();
        let resolve = || Ok(AppPaths::from_root(root.clone()));
        let owner = try_acquire_update_session_lock(&root).expect("desktop owns root");
        let mut entries = 0;
        let rejected = with_sync_root(resolve, |_| {
            entries += 1;
            ExitCode::SUCCESS
        });
        assert_eq!(entries, 0);
        assert_eq!(rejected, ExitCode::FAILURE);
        drop(owner);

        let mut resolutions = 0;
        let moved = with_sync_root(
            || {
                resolutions += 1;
                Ok(AppPaths::from_root(if resolutions == 1 {
                    root.clone()
                } else {
                    root.join("other")
                }))
            },
            |_| ExitCode::SUCCESS,
        );
        assert_eq!(moved, ExitCode::FAILURE);
        assert!(!root.join("other").exists());

        for outcome in [ExitCode::FAILURE, ExitCode::SUCCESS] {
            let result = with_sync_root(resolve, |paths| {
                assert_eq!(paths.data_dir, root);
                assert!(try_acquire_update_session_lock(&root).is_none());
                entries += 1;
                outcome
            });
            assert_eq!(result, outcome);
            assert!(try_acquire_update_session_lock(&root).is_some());
        }
        assert_eq!(entries, 2);
    }

    #[test]
    fn sync_cli_summary_distinguishes_complete_partial_and_deferred_runs() {
        let complete = format_sync_cli_summary(SyncRunReport {
            pushed_events: 1,
            pulled_events: 2,
            pushed_blobs: 0,
            pulled_blobs: 0,
            status: SyncCompletionStatus::Complete,
            has_more_pending: false,
            replay_remaining: false,
        });
        assert_eq!(
            complete,
            "pulled=2 pushed=1 status=complete has_more=false replay_remaining=false"
        );

        let partial = format_sync_cli_summary(SyncRunReport {
            pushed_events: 0,
            pulled_events: 1,
            pushed_blobs: 0,
            pulled_blobs: 0,
            status: SyncCompletionStatus::PartialProgress,
            has_more_pending: true,
            replay_remaining: true,
        });
        assert_eq!(
            partial,
            "pulled=1 pushed=0 status=partial_progress has_more=true replay_remaining=true"
        );

        let deferred = format_sync_cli_summary(SyncRunReport {
            pushed_events: 0,
            pulled_events: 0,
            pushed_blobs: 0,
            pulled_blobs: 0,
            status: SyncCompletionStatus::DeferredByBudget,
            has_more_pending: true,
            replay_remaining: false,
        });
        assert_eq!(
            deferred,
            "pulled=0 pushed=0 status=deferred_by_budget has_more=true replay_remaining=false"
        );
    }

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    #[test]
    fn sync_cli_overrides_map_to_triggers_and_directions_with_auto_defaults() {
        assert_eq!(
            parse_sync_trigger(&args(&["clipboardx"])),
            WebDavSyncTrigger::AutoPeriodic
        );
        assert_eq!(
            parse_sync_trigger(&args(&["clipboardx", "--sync-trigger=mutation"])),
            WebDavSyncTrigger::AutoMutation
        );
        assert_eq!(
            parse_sync_trigger(&args(&["clipboardx", "--sync-trigger=summon"])),
            WebDavSyncTrigger::PanelSummon
        );
        assert_eq!(
            parse_sync_trigger(&args(&["clipboardx", "--sync-trigger= periodic "])),
            WebDavSyncTrigger::AutoPeriodic
        );
        assert_eq!(
            parse_sync_trigger(&args(&["clipboardx", "--sync-trigger=unknown"])),
            WebDavSyncTrigger::AutoPeriodic
        );

        assert_eq!(
            parse_sync_direction(&args(&["clipboardx"])),
            SyncDirection::Bidirectional
        );
        assert_eq!(
            parse_sync_direction(&args(&["clipboardx", "--sync-direction=push"])),
            SyncDirection::PushOnly
        );
        assert_eq!(
            parse_sync_direction(&args(&["clipboardx", "--sync-direction=pull"])),
            SyncDirection::PullOnly
        );
        assert_eq!(
            parse_sync_direction(&args(&["clipboardx", "--sync-direction= both "])),
            SyncDirection::Bidirectional
        );
        assert_eq!(
            parse_sync_direction(&args(&["clipboardx", "--sync-direction=sideways"])),
            SyncDirection::Bidirectional
        );
    }

    #[test]
    fn counterexample_sync_cli_overrides_ignore_lookalikes_and_keep_first_match() {
        // Flags without the `=` value form or with a prefix/suffix are ignored.
        assert_eq!(
            parse_sync_trigger(&args(&["clipboardx", "--sync-trigger", "mutation"])),
            WebDavSyncTrigger::AutoPeriodic
        );
        assert_eq!(
            parse_sync_trigger(&args(&["clipboardx", "prefix--sync-trigger=summon"])),
            WebDavSyncTrigger::AutoPeriodic
        );
        assert_eq!(
            parse_sync_trigger(&args(&["clipboardx", "--sync-trigger=mutation=extra"])),
            WebDavSyncTrigger::AutoPeriodic
        );
        assert_eq!(
            parse_sync_direction(&args(&["clipboardx", "prefix--sync-direction=push"])),
            SyncDirection::Bidirectional
        );

        // Duplicate overrides keep the first occurrence, matching the original `find_map` order.
        assert_eq!(
            parse_sync_trigger(&args(&[
                "clipboardx",
                "--sync-trigger=summon",
                "--sync-trigger=mutation",
            ])),
            WebDavSyncTrigger::PanelSummon
        );
        assert_eq!(
            parse_sync_direction(&args(&[
                "clipboardx",
                "--sync-direction=pull",
                "--sync-direction=push",
            ])),
            SyncDirection::PullOnly
        );

        // Empty value falls back to the automatic default instead of a manual trigger.
        assert_eq!(
            parse_sync_trigger(&args(&["clipboardx", "--sync-trigger="])),
            WebDavSyncTrigger::AutoPeriodic
        );
        assert_eq!(
            parse_sync_direction(&args(&["clipboardx", "--sync-direction="])),
            SyncDirection::Bidirectional
        );
    }
}
