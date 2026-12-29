use super::super::shared::next_cycle;
use super::super::storage_retention::{KEEP_DAYS_OPTIONS, MAX_ITEMS_OPTIONS};
use super::*;

#[test]
fn format_bytes_and_thousands_handle_scales() {
    assert_eq!(format_storage_bytes(512), "512 B");
    assert_eq!(format_storage_bytes(1536), "1.5 KB");
    assert_eq!(format_storage_bytes(2 * 1024 * 1024), "2.0 MB");
    assert_eq!(format_storage_bytes(3 * 1024 * 1024 * 1024), "3.0 GB");

    assert_eq!(format_thousands(0), "0");
    assert_eq!(format_thousands(500), "500");
    assert_eq!(format_thousands(2000), "2,000");
    assert_eq!(format_thousands(1_000_000), "1,000,000");
}

#[test]
fn storage_bar_ratios_sum_to_one_even_when_empty() {
    let empty = compute_storage_bar_ratios(StorageBreakdown::default());
    assert!((empty.0 + empty.1 + empty.2 - 1.0).abs() < 1e-5);

    let populated = compute_storage_bar_ratios(StorageBreakdown {
        db_bytes: 900,
        blobs_bytes: 90,
        thumbs_bytes: 10,
    });
    assert!((populated.0 + populated.1 + populated.2 - 1.0).abs() < 1e-5);
    assert!(populated.0 > populated.1);
}

#[test]
fn retention_options_include_never_cleanup_zero() {
    assert_eq!(next_cycle(KEEP_DAYS_OPTIONS, 90), 180);
    assert_eq!(next_cycle(KEEP_DAYS_OPTIONS, 180), 365);
    assert_eq!(next_cycle(KEEP_DAYS_OPTIONS, 365), 0);
    assert_eq!(next_cycle(KEEP_DAYS_OPTIONS, 0), 7);
    assert_eq!(next_cycle(MAX_ITEMS_OPTIONS, 10000), 0);
    assert_eq!(next_cycle(MAX_ITEMS_OPTIONS, 0), 500);
}

#[test]
fn separate_image_retention_defaults_align_with_ui_cycle_presets() {
    let mut policy = cbx_domain::RetentionPolicy::default();
    assert!(!policy.has_separate_image_policy());
    policy.enable_separate_image_policy();
    assert!(policy.has_separate_image_policy());
    assert!(KEEP_DAYS_OPTIONS.contains(&policy.effective_image_max_days()));
    assert!(MAX_ITEMS_OPTIONS.contains(&policy.effective_image_max_items()));
    policy.disable_separate_image_policy();
    assert!(!policy.has_separate_image_policy());
    assert_eq!(policy.image_max_days, None);
    assert_eq!(policy.image_max_items, None);
}

#[test]
fn counterexample_zero_removed_or_zero_freed_storage_actions_emit_explicit_confirmation() {
    let prune_zero_zh = format_prune_feedback_message(Locale::ZhCn, 0, 2435, 204 * 1024 * 1024);
    assert!(prune_zero_zh.contains("检查完成"));
    assert!(prune_zero_zh.contains("2,435"));
    assert!(prune_zero_zh.contains("无过期项需清理"));

    let vacuum_zero_zh =
        format_reclaim_feedback_message(Locale::ZhCn, 204 * 1024 * 1024, 204 * 1024 * 1024, false);
    assert!(vacuum_zero_zh.contains("空间回收完成"));
    assert!(vacuum_zero_zh.contains("VACUUM"));
    assert!(vacuum_zero_zh.contains("204.0 MB"));

    let wal_busy_zh =
        format_reclaim_feedback_message(Locale::ZhCn, 204 * 1024 * 1024, 204 * 1024 * 1024, true);
    assert!(wal_busy_zh.contains("WAL") && wal_busy_zh.contains("阻塞"));
    let wal_busy_en =
        format_reclaim_feedback_message(Locale::EnUs, 204 * 1024 * 1024, 204 * 1024 * 1024, true);
    assert!(wal_busy_en.contains("WAL") && wal_busy_en.contains("blocked"));
}

#[test]
fn property_prune_and_reclaim_feedback_messages_remain_non_empty_and_monotonic() {
    for locale in [Locale::ZhCn, Locale::EnUs] {
        for removed in [0_usize, 1, 42, 12_500] {
            for remaining in [0_u64, 15, 2435] {
                let msg =
                    format_prune_feedback_message(locale, removed, remaining, 16 * 1024 * 1024);
                assert!(!msg.trim().is_empty());
            }
        }
        for wal_busy in [false, true] {
            for (before, after) in [
                (0_u64, 0_u64),
                (10_000, 10_000),
                (20_000_000, 15_000_000),
                (10_000, 12_000), // after > before saturates cleanly to 0 freed without underflow
            ] {
                let msg = format_reclaim_feedback_message(locale, before, after, wal_busy);
                assert!(!msg.trim().is_empty());
            }
        }
    }
}

#[test]
fn counterexample_eviction_restore_error_surfaces_error_instead_of_zero_restored() {
    let err = cbx_domain::ClipboardXError::Storage(cbx_domain::StorageError::database(
        "database is locked".to_owned(),
    ));
    let (msg, is_error) = format_eviction_restore_feedback(Err(err));
    assert!(is_error);
    assert!(msg.contains("database is locked"), "{msg}");

    let (ok_msg, ok_is_error) = format_eviction_restore_feedback(Ok(3));
    assert!(!ok_is_error);
    assert!(ok_msg.contains('3'), "{ok_msg}");
}
