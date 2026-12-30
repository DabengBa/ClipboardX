use super::*;
use crate::paths::DataDirSource;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn unique_temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "cbx_storage_mig_{label}_{}_{nanos}_{seq}",
        std::process::id()
    ));
    let _ = fs::create_dir_all(&dir);
    dir
}

struct TempCleanup(PathBuf);

impl Drop for TempCleanup {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn corrupted_storage_pointer_fails_closed_instead_of_silently_resetting() -> TestResult {
    let root = unique_temp_dir("fail_closed");
    let _guard = TempCleanup(root.clone());

    // Missing file returns clean default.
    let initial = load_storage_location_config(&root)?;
    assert_eq!(initial, StorageLocationConfig::default());

    // Corrupted TOML must fail closed.
    fs::write(storage_location_pointer_path(&root), b"version = [broken")?;
    let res = load_storage_location_config(&root);
    assert!(matches!(res, Err(ClipboardXError::Config(_))));
    Ok(())
}

#[test]
fn validation_rejects_same_nested_parent_file_and_externally_locked_paths() -> TestResult {
    let sandbox = unique_temp_dir("validation");
    let _guard = TempCleanup(sandbox.clone());

    let current = sandbox.join("active").join("cbx");
    let bootstrap = sandbox.join("bootstrap");
    fs::create_dir_all(&current)?;
    fs::create_dir_all(&bootstrap)?;

    let paths = AppPaths::from_root_with_meta(
        current.clone(),
        bootstrap.clone(),
        DataDirSource::CustomPointer,
    );

    // Same directory rejected.
    assert_eq!(
        inspect_and_plan_storage_switch(&paths, &current),
        Err(StorageSwitchValidationError::SameDirectory)
    );
    // Subdirectory inside current rejected.
    assert_eq!(
        inspect_and_plan_storage_switch(&paths, &current.join("nested")),
        Err(StorageSwitchValidationError::TargetInsideCurrent)
    );
    // Parent of current rejected.
    assert_eq!(
        inspect_and_plan_storage_switch(&paths, &sandbox.join("active")),
        Err(StorageSwitchValidationError::CurrentInsideTarget)
    );
    // Regular file rejected.
    let some_file = sandbox.join("not_a_dir.txt");
    fs::write(&some_file, b"hello")?;
    assert_eq!(
        inspect_and_plan_storage_switch(&paths, &some_file),
        Err(StorageSwitchValidationError::TargetIsFile)
    );

    // Portable / CLI / Env locked paths reject pointer changes.
    let portable_paths = AppPaths::from_root_with_meta(current, bootstrap, DataDirSource::Portable);
    assert_eq!(
        inspect_and_plan_storage_switch(&portable_paths, &sandbox.join("other")),
        Err(StorageSwitchValidationError::ExternallyLocked)
    );
    Ok(())
}

#[test]
fn full_migration_moves_persistent_data_keeps_pointer_and_restores_default() -> TestResult {
    let sandbox = unique_temp_dir("full_cycle");
    let _guard = TempCleanup(sandbox.clone());

    let bootstrap = sandbox.join("c_drive_appdata");
    let custom_d = sandbox.join("d_drive_clipboardx");
    fs::create_dir_all(bootstrap.join("blobs").join("ab"))?;
    fs::create_dir_all(bootstrap.join("plugins").join("ocr"))?;
    fs::create_dir_all(bootstrap.join("logs"))?;
    fs::create_dir_all(bootstrap.join("paste_staging"))?;
    fs::write(bootstrap.join("config.toml"), b"locale = \"zh-CN\"\n")?;
    fs::write(bootstrap.join("history.db"), b"SQLITE_HISTORY_PAYLOAD")?;
    fs::write(bootstrap.join("vault.db"), b"SQLITE_VAULT_PAYLOAD")?;
    fs::write(bootstrap.join("vault.key.json"), b"{\"kdf\":\"argon2id\"}")?;
    fs::write(
        bootstrap.join(".master.key"),
        b"32_BYTE_MASTER_KEY_MATERIAL_____",
    )?;
    fs::write(
        bootstrap.join("blobs").join("ab").join("img1.png"),
        b"PNGDATA",
    )?;
    fs::write(
        bootstrap.join("plugins").join("ocr").join("plugin.json"),
        b"{}",
    )?;
    fs::write(
        bootstrap.join("logs").join("clipboardx.log.2026-12-09"),
        b"INFO ok",
    )?;
    fs::write(
        bootstrap.join("paste_staging").join("temp.png"),
        b"TRANSIENT",
    )?;
    fs::create_dir_all(bootstrap.join("wakeup_queue"))?;
    fs::write(bootstrap.join("wakeup_queue/stale.cmd"), b"paste-slot:1")?;
    fs::write(bootstrap.join("wakeup.signal"), b"toggle")?;

    let default_paths = AppPaths::from_root_with_meta(
        bootstrap.clone(),
        bootstrap.clone(),
        DataDirSource::OsDefault,
    );

    let plan = inspect_and_plan_storage_switch(&default_paths, &custom_d)?;
    assert_eq!(plan.mode, StorageSwitchMode::MigrateCurrent);
    assert!(!plan.target_is_default);
    assert!(plan.estimated_bytes > 0);

    stage_pending_storage_switch(&bootstrap, &plan)?;
    let notice = reconcile_pending_storage_migration_in(&bootstrap)?;
    assert_eq!(
        notice,
        Some(MigrationNotice {
            kind: MigrationNoticeKind::Migrated,
            target_dir: custom_d.clone(),
            detail: None,
        })
    );

    // Verify pointer switched and all persistent files arrived intact on D drive.
    let cfg = load_storage_location_config(&bootstrap)?;
    assert_eq!(cfg.custom_data_dir.as_deref(), Some(custom_d.as_path()));
    assert!(cfg.pending_migration.is_none());
    assert_eq!(
        fs::read(custom_d.join("history.db"))?,
        b"SQLITE_HISTORY_PAYLOAD"
    );
    assert_eq!(
        fs::read(custom_d.join("vault.db"))?,
        b"SQLITE_VAULT_PAYLOAD"
    );
    assert_eq!(
        fs::read(custom_d.join("vault.key.json"))?,
        b"{\"kdf\":\"argon2id\"}"
    );
    assert_eq!(
        fs::read(custom_d.join(".master.key"))?,
        b"32_BYTE_MASTER_KEY_MATERIAL_____"
    );
    assert_eq!(
        fs::read(custom_d.join("blobs").join("ab").join("img1.png"))?,
        b"PNGDATA"
    );
    assert_eq!(
        fs::read(custom_d.join("plugins").join("ocr").join("plugin.json"))?,
        b"{}"
    );
    // Transient entries (including diagnostic logs and update staging) were NOT copied.
    assert!(!custom_d.join("logs").exists());
    assert!(!custom_d.join("updates").exists());
    assert!(!custom_d.join("paste_staging").exists());
    assert!(!custom_d.join("wakeup_queue").exists());
    assert!(!custom_d.join("wakeup.signal").exists());

    // C drive old heavy files and disposable transient caches were cleaned, leaving only `storage-location.toml`.
    assert!(storage_location_pointer_path(&bootstrap).is_file());
    assert!(!bootstrap.join("history.db").exists());
    assert!(!bootstrap.join("vault.db").exists());
    assert!(!bootstrap.join("blobs").exists());
    assert!(!bootstrap.join("logs").exists());
    assert!(!bootstrap.join("paste_staging").exists());

    // Consuming notice clears `last_notice` once.
    let taken = take_last_migration_notice(&bootstrap);
    assert_eq!(
        taken.as_ref().map(|n| n.kind),
        Some(MigrationNoticeKind::Migrated)
    );
    assert_eq!(take_last_migration_notice(&bootstrap), None);

    // Now restore back to default directory.
    let custom_paths = AppPaths::from_root_with_meta(
        custom_d.clone(),
        bootstrap.clone(),
        DataDirSource::CustomPointer,
    );
    let restore_plan = plan_restore_default_storage(&custom_paths)?;
    assert!(restore_plan.target_is_default);
    assert_eq!(restore_plan.mode, StorageSwitchMode::MigrateCurrent);

    stage_pending_storage_switch(&bootstrap, &restore_plan)?;
    let restore_notice = reconcile_pending_storage_migration_in(&bootstrap)?;
    assert_eq!(
        restore_notice.as_ref().map(|n| n.kind),
        Some(MigrationNoticeKind::RestoredDefault)
    );
    let final_cfg = load_storage_location_config(&bootstrap)?;
    assert!(final_cfg.custom_data_dir.is_none());
    assert_eq!(
        fs::read(bootstrap.join("history.db"))?,
        b"SQLITE_HISTORY_PAYLOAD"
    );
    assert!(!custom_d.join("history.db").exists());
    Ok(())
}

#[test]
fn attach_existing_dataset_switches_pointer_without_overwriting_target() -> TestResult {
    let sandbox = unique_temp_dir("attach_existing");
    let _guard = TempCleanup(sandbox.clone());

    let bootstrap = sandbox.join("default_dir");
    let existing_d = sandbox.join("existing_d_dir");
    fs::create_dir_all(&bootstrap)?;
    fs::create_dir_all(&existing_d)?;
    fs::write(bootstrap.join("history.db"), b"FRESH_EMPTY_DB")?;
    fs::write(existing_d.join("history.db"), b"TREASURED_EXISTING_DB")?;

    let paths = AppPaths::from_root_with_meta(
        bootstrap.clone(),
        bootstrap.clone(),
        DataDirSource::OsDefault,
    );
    let plan = inspect_and_plan_storage_switch(&paths, &existing_d)?;
    assert_eq!(plan.mode, StorageSwitchMode::AttachExisting);

    stage_pending_storage_switch(&bootstrap, &plan)?;
    let notice = reconcile_pending_storage_migration_in(&bootstrap)?;
    assert_eq!(
        notice.as_ref().map(|n| n.kind),
        Some(MigrationNoticeKind::AttachedExisting)
    );
    // Existing database on D drive was NOT overwritten, and source C drive remains intact.
    assert_eq!(
        fs::read(existing_d.join("history.db"))?,
        b"TREASURED_EXISTING_DB"
    );
    assert_eq!(fs::read(bootstrap.join("history.db"))?, b"FRESH_EMPTY_DB");
    Ok(())
}

#[test]
fn failed_migration_rolls_back_cleanly_and_preserves_original_data() -> TestResult {
    let sandbox = unique_temp_dir("rollback_on_err");
    let _guard = TempCleanup(sandbox.clone());

    let bootstrap = sandbox.join("default_dir");
    fs::create_dir_all(&bootstrap)?;
    fs::write(bootstrap.join("history.db"), b"PRECIOUS_DATA")?;

    // Force failure by blocking `to_dir` with a regular file after staging.
    let blocked_target = sandbox.join("blocked_target");
    fs::write(&blocked_target, b"i am a file blocking mkdir")?;

    let cfg = StorageLocationConfig {
        version: POINTER_SCHEMA_VERSION,
        custom_data_dir: None,
        pending_migration: Some(PendingStorageMigration {
            from_dir: bootstrap.clone(),
            to_dir: blocked_target.clone(),
            target_is_default: false,
            mode: StorageSwitchMode::MigrateCurrent,
        }),
        last_notice: None,
    };
    save_storage_location_config_atomic(&bootstrap, &cfg)?;

    let notice = reconcile_pending_storage_migration_in(&bootstrap)?;
    assert!(matches!(
        notice,
        Some(MigrationNotice {
            kind: MigrationNoticeKind::RolledBackError,
            ..
        })
    ));
    let after = load_storage_location_config(&bootstrap)?;
    assert!(after.custom_data_dir.is_none());
    assert!(after.pending_migration.is_none());
    assert_eq!(fs::read(bootstrap.join("history.db"))?, b"PRECIOUS_DATA");
    Ok(())
}

#[test]
fn counterexample_migration_skips_oversized_logs_and_updates_and_cleans_source_transients()
-> TestResult {
    let sandbox = unique_temp_dir("skip_oversized_logs_updates");
    let _guard = TempCleanup(sandbox.clone());

    let bootstrap = sandbox.join("c_drive");
    let target_d = sandbox.join("d_drive");
    fs::create_dir_all(bootstrap.join("logs"))?;
    fs::create_dir_all(bootstrap.join("updates"))?;
    fs::write(bootstrap.join("history.db"), b"USER_HISTORY_14MB")?;
    fs::write(
        bootstrap.join("logs").join("clipboardx.log.2026-12-06"),
        vec![b'E'; 128 * 1024],
    )?;
    fs::write(
        bootstrap
            .join("updates")
            .join(".unverified-release-0.8.4.part"),
        vec![b'U'; 64 * 1024],
    )?;

    let paths = AppPaths::from_root_with_meta(
        bootstrap.clone(),
        bootstrap.clone(),
        DataDirSource::OsDefault,
    );
    let plan = inspect_and_plan_storage_switch(&paths, &target_d)?;
    assert_eq!(plan.mode, StorageSwitchMode::MigrateCurrent);
    assert_eq!(
        plan.estimated_bytes,
        b"USER_HISTORY_14MB".len() as u64,
        "estimated migration size must exclude diagnostic logs and update staging"
    );

    stage_pending_storage_switch(&bootstrap, &plan)?;
    let notice = reconcile_pending_storage_migration_in(&bootstrap)?;
    assert_eq!(
        notice.as_ref().map(|n| n.kind),
        Some(MigrationNoticeKind::Migrated)
    );
    assert_eq!(fs::read(target_d.join("history.db"))?, b"USER_HISTORY_14MB");
    assert!(!target_d.join("logs").exists());
    assert!(!target_d.join("updates").exists());
    assert!(!bootstrap.join("logs").exists());
    assert!(!bootstrap.join("updates").exists());
    assert!(storage_location_pointer_path(&bootstrap).is_file());
    Ok(())
}

proptest::proptest! {
    #![proptest_config(proptest::prelude::ProptestConfig::with_cases(24))]

    #[test]
    fn property_migration_excludes_transients_and_matches_exact_persistent_bytes(
        history_len in 1usize..4096,
        blob_len in 1usize..2048,
        log_len in 1usize..8192,
        update_len in 1usize..8192,
        staging_len in 1usize..4096,
    ) {
        let sandbox = unique_temp_dir("prop_transient_exclude");
        let _guard = TempCleanup(sandbox.clone());

        let bootstrap = sandbox.join("src_drive");
        let target = sandbox.join("dst_drive");
        proptest::prop_assert!(fs::create_dir_all(bootstrap.join("blobs")).is_ok());
        proptest::prop_assert!(fs::create_dir_all(bootstrap.join("logs")).is_ok());
        proptest::prop_assert!(fs::create_dir_all(bootstrap.join("updates")).is_ok());
        proptest::prop_assert!(fs::create_dir_all(bootstrap.join("paste_staging")).is_ok());

        let history_bytes = vec![b'H'; history_len];
        let blob_bytes = vec![b'B'; blob_len];
        proptest::prop_assert!(fs::write(bootstrap.join("history.db"), &history_bytes).is_ok());
        proptest::prop_assert!(fs::write(bootstrap.join("blobs").join("item.bin"), &blob_bytes).is_ok());
        proptest::prop_assert!(fs::write(bootstrap.join("logs").join("clipboardx.log.2026-12-06"), vec![b'L'; log_len]).is_ok());
        proptest::prop_assert!(fs::write(bootstrap.join("updates").join("staged.bin"), vec![b'U'; update_len]).is_ok());
        proptest::prop_assert!(fs::write(bootstrap.join("paste_staging").join("tmp.png"), vec![b'P'; staging_len]).is_ok());

        let paths = AppPaths::from_root_with_meta(
            bootstrap.clone(),
            bootstrap.clone(),
            DataDirSource::OsDefault,
        );
        let plan = inspect_and_plan_storage_switch(&paths, &target);
        proptest::prop_assert!(plan.is_ok());
        if let Ok(plan) = plan {
            proptest::prop_assert_eq!(plan.mode, StorageSwitchMode::MigrateCurrent);
            proptest::prop_assert_eq!(
                plan.estimated_bytes,
                (history_len + blob_len) as u64
            );
            proptest::prop_assert!(stage_pending_storage_switch(&bootstrap, &plan).is_ok());
            let notice = reconcile_pending_storage_migration_in(&bootstrap);
            proptest::prop_assert!(notice.is_ok());
            let actual_history = fs::read(target.join("history.db")).ok();
            proptest::prop_assert_eq!(
                actual_history.as_deref(),
                Some(history_bytes.as_slice())
            );
            let actual_blob = fs::read(target.join("blobs").join("item.bin")).ok();
            proptest::prop_assert_eq!(
                actual_blob.as_deref(),
                Some(blob_bytes.as_slice())
            );
            proptest::prop_assert!(!target.join("logs").exists());
            proptest::prop_assert!(!target.join("updates").exists());
            proptest::prop_assert!(!target.join("paste_staging").exists());
            proptest::prop_assert!(!bootstrap.join("logs").exists());
            proptest::prop_assert!(!bootstrap.join("updates").exists());
            proptest::prop_assert!(!bootstrap.join("paste_staging").exists());
            proptest::prop_assert!(storage_location_pointer_path(&bootstrap).is_file());
        }
    }
}

#[test]
fn counterexample_migrate_current_refuses_to_clobber_existing_dataset_in_target_dir() -> TestResult
{
    let bootstrap = unique_temp_dir("conflict_boot");
    let target = unique_temp_dir("conflict_target");
    fs::write(bootstrap.join("history.db"), b"source-history-v1")?;
    fs::write(
        target.join("history.db"),
        b"existing-target-history-precious",
    )?;

    let cfg = StorageLocationConfig {
        pending_migration: Some(PendingStorageMigration {
            from_dir: bootstrap.clone(),
            to_dir: target.clone(),
            target_is_default: false,
            mode: StorageSwitchMode::MigrateCurrent,
        }),
        ..StorageLocationConfig::default()
    };
    save_storage_location_config_atomic(&bootstrap, &cfg)?;

    let notice = reconcile_pending_storage_migration_in(&bootstrap)?
        .ok_or("expected RolledBackError notice")?;
    assert_eq!(notice.kind, MigrationNoticeKind::RolledBackError);
    assert_eq!(
        fs::read(target.join("history.db"))?,
        b"existing-target-history-precious"
    );
    assert_eq!(
        fs::read(bootstrap.join("history.db"))?,
        b"source-history-v1"
    );

    let sync_only_dir = unique_temp_dir("sync_creds_marker");
    fs::write(
        sync_only_dir.join(".sync_credentials.enc"),
        b"encrypted-webdav-creds",
    )?;
    assert!(directory_contains_existing_dataset(&sync_only_dir));
    let _ = fs::remove_dir_all(&sync_only_dir);

    let _ = fs::remove_dir_all(&bootstrap);
    let _ = fs::remove_dir_all(&target);
    Ok(())
}

#[test]
fn counterexample_interrupted_migration_sentinel_is_never_treated_as_attachable_dataset()
-> TestResult {
    let bootstrap = unique_temp_dir("interrupted_boot");
    let target = unique_temp_dir("interrupted_target");
    fs::write(bootstrap.join("history.db"), b"source-history-v1")?;

    // Simulate an interrupted migration: partial `history.db` plus in-progress sentinel.
    fs::write(target.join("history.db"), b"partial-copy")?;
    fs::write(target.join(MIGRATION_IN_PROGRESS_MARKER), b"in-progress")?;

    assert!(directory_has_incomplete_migration(&target));
    assert!(
        !directory_contains_existing_dataset(&target),
        "interrupted migration directory must never be classified as a complete existing dataset"
    );

    // Selecting this target directory must plan `MigrateCurrent`, not `AttachExisting`.
    let paths = AppPaths::from_root(bootstrap.clone());
    let plan = inspect_and_plan_storage_switch(&paths, &target)
        .map_err(|err| std::io::Error::other(err.to_string()))?;
    assert_eq!(plan.mode, StorageSwitchMode::MigrateCurrent);

    // Even if an explicit `AttachExisting` was staged against an interrupted target, startup
    // reconciliation must fail closed instead of switching to the partial dataset.
    let attach_cfg = StorageLocationConfig {
        pending_migration: Some(PendingStorageMigration {
            from_dir: bootstrap.clone(),
            to_dir: target.clone(),
            target_is_default: false,
            mode: StorageSwitchMode::AttachExisting,
        }),
        ..StorageLocationConfig::default()
    };
    save_storage_location_config_atomic(&bootstrap, &attach_cfg)?;
    let attach_notice = reconcile_pending_storage_migration_in(&bootstrap)?
        .ok_or("expected RolledBackError notice")?;
    assert_eq!(attach_notice.kind, MigrationNoticeKind::RolledBackError);
    assert_eq!(
        load_storage_location_config(&bootstrap)?.custom_data_dir,
        None
    );

    // Re-running `MigrateCurrent` against the interrupted target overwrites the partial copy
    // cleanly and removes the in-progress sentinel upon commit.
    let retry_cfg = StorageLocationConfig {
        pending_migration: Some(PendingStorageMigration {
            from_dir: bootstrap.clone(),
            to_dir: target.clone(),
            target_is_default: false,
            mode: StorageSwitchMode::MigrateCurrent,
        }),
        ..StorageLocationConfig::default()
    };
    save_storage_location_config_atomic(&bootstrap, &retry_cfg)?;
    let retry_notice =
        reconcile_pending_storage_migration_in(&bootstrap)?.ok_or("expected Migrated notice")?;
    assert_eq!(retry_notice.kind, MigrationNoticeKind::Migrated);
    assert!(!directory_has_incomplete_migration(&target));
    assert!(directory_contains_existing_dataset(&target));
    assert_eq!(fs::read(target.join("history.db"))?, b"source-history-v1");

    let _ = fs::remove_dir_all(&bootstrap);
    let _ = fs::remove_dir_all(&target);
    Ok(())
}

#[test]
fn property_interrupted_migration_sentinel_overrides_every_dataset_marker() -> TestResult {
    for (idx, marker) in EXISTING_DATASET_MARKERS.iter().enumerate() {
        let dir = unique_temp_dir(&format!("sentinel_prop_{idx}"));
        fs::write(dir.join(marker), b"marker-bytes")?;
        assert!(directory_contains_existing_dataset(&dir));

        fs::write(dir.join(MIGRATION_IN_PROGRESS_MARKER), b"in-progress")?;
        assert!(directory_has_incomplete_migration(&dir));
        assert!(
            !directory_contains_existing_dataset(&dir),
            "sentinel must override dataset marker `{marker}`"
        );

        fs::remove_file(dir.join(MIGRATION_IN_PROGRESS_MARKER))?;
        assert!(directory_contains_existing_dataset(&dir));
        let _ = fs::remove_dir_all(&dir);
    }
    Ok(())
}

#[test]
fn migration_declines_locked_target_without_consuming_the_pointer_or_copying() -> TestResult {
    let root = unique_temp_dir("locked_target");
    let _cleanup = TempCleanup(root.clone());
    let source = root.join("source");
    let destination = root.join("destination");
    fs::create_dir(&source)?;
    fs::write(source.join("history.db"), b"synthetic dataset")?;
    let config = StorageLocationConfig {
        custom_data_dir: Some(source.clone()),
        pending_migration: Some(PendingStorageMigration {
            from_dir: source.clone(),
            to_dir: destination.clone(),
            target_is_default: false,
            mode: StorageSwitchMode::MigrateCurrent,
        }),
        ..StorageLocationConfig::default()
    };
    save_storage_location_config_atomic(&root, &config)?;
    let snapshot = fs::read(storage_location_pointer_path(&root))?;
    let result = reconcile_pending_storage_migration_with(&root, |dir| {
        if dir == destination {
            return Err(ClipboardXError::config("simulated held update session"));
        }
        assert_eq!(dir, source);
        Ok(())
    });

    assert!(result.is_err());
    assert_eq!(fs::read(storage_location_pointer_path(&root))?, snapshot);
    assert_eq!(fs::read(source.join("history.db"))?, b"synthetic dataset");
    assert!(!destination.exists());
    Ok(())
}

#[test]
fn migration_lock_does_not_recreate_missing_source_or_copy_lock_files() -> TestResult {
    let root = unique_temp_dir("missing_source_lock");
    let _cleanup = TempCleanup(root.clone());
    let source = root.join("absent-source");
    let destination = root.join("destination");
    save_storage_location_config_atomic(
        &root,
        &StorageLocationConfig {
            custom_data_dir: Some(source.clone()),
            pending_migration: Some(PendingStorageMigration {
                from_dir: source.clone(),
                to_dir: destination.clone(),
                target_is_default: false,
                mode: StorageSwitchMode::MigrateCurrent,
            }),
            ..StorageLocationConfig::default()
        },
    )?;
    let pointer = storage_location_pointer_path(&root);
    let saved = fs::read(&pointer)?;
    let mut requests = Vec::new();
    let result = reconcile_pending_storage_migration_with(&root, |dir| {
        requests.push(dir.to_owned());
        Ok(())
    });
    assert!(result.is_err());
    assert!(requests.is_empty());
    assert_eq!(fs::read(&pointer)?, saved);
    assert!(!source.exists() && !destination.exists());

    fs::create_dir(&source)?;
    fs::write(source.join("update-session.lock"), b"source lock")?;
    fs::write(source.join("history.db"), b"reconnected")?;
    let notice = reconcile_pending_storage_migration_with(&root, |dir| {
        if dir == destination {
            fs::create_dir(dir).map_err(|err| ClipboardXError::config(err.to_string()))?;
            fs::write(dir.join("update-session.lock"), b"target lock")
                .map_err(|err| ClipboardXError::config(err.to_string()))?;
        }
        Ok(())
    })?
    .ok_or("expected migration notice")?;
    assert_eq!(notice.kind, MigrationNoticeKind::Migrated);
    assert_eq!(fs::read(destination.join("history.db"))?, b"reconnected");
    assert_eq!(
        fs::read(destination.join("update-session.lock"))?,
        b"target lock"
    );
    assert_eq!(
        fs::read(source.join("update-session.lock"))?,
        b"source lock"
    );
    Ok(())
}

#[test]
fn disappearing_endpoints_never_select_an_empty_dataset() -> TestResult {
    let root = unique_temp_dir("disconnected_endpoint");
    let _cleanup = TempCleanup(root.clone());
    let source = root.join("source");
    let target = root.join("target");
    let pointer = storage_location_pointer_path(&root);
    for mode in [
        StorageSwitchMode::MigrateCurrent,
        StorageSwitchMode::AttachExisting,
    ] {
        fs::create_dir_all(&source)?;
        fs::create_dir_all(&target)?;
        let mut config = StorageLocationConfig {
            custom_data_dir: Some(source.clone()),
            pending_migration: Some(PendingStorageMigration {
                from_dir: source.clone(),
                to_dir: target.clone(),
                target_is_default: false,
                mode,
            }),
            ..Default::default()
        };
        save_storage_location_config_atomic(&root, &config)?;
        let saved = fs::read(&pointer)?;
        if mode == StorageSwitchMode::MigrateCurrent {
            let result = reconcile_pending_storage_migration_with(&root, |dir| {
                if dir == target {
                    fs::remove_dir(&source)
                        .map_err(|err| ClipboardXError::config(err.to_string()))?;
                }
                Ok(())
            });
            assert!(result.is_err());
            assert_eq!(fs::read(&pointer)?, saved);
        } else {
            fs::remove_dir(&target)?;
            assert!(reconcile_pending_storage_migration_in(&root).is_err());
            assert!(!target.exists());
            assert_eq!(fs::read(&pointer)?, saved);
            fs::create_dir(&target)?;
            fs::write(target.join("history.db"), b"existing")?;
            let notice = reconcile_pending_storage_migration_with(&root, |dir| {
                if dir == target {
                    fs::remove_file(target.join("history.db"))
                        .map_err(|err| ClipboardXError::config(err.to_string()))?;
                }
                Ok(())
            })?
            .ok_or("missing rollback")?;
            assert_eq!(notice.kind, MigrationNoticeKind::RolledBackError);
            assert_eq!(
                load_storage_location_config(&root)?
                    .custom_data_dir
                    .as_ref(),
                Some(&source)
            );
        }
        config.custom_data_dir = Some(root.join("other"));
        save_storage_location_config_atomic(&root, &config)?;
        assert!(reconcile_pending_storage_migration_in(&root).is_err());
        assert_eq!(load_storage_location_config(&root)?, config);
    }
    Ok(())
}
