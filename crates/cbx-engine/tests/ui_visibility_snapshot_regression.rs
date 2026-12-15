//! Counterexample and property-based regression tests guarding `CoreEngine` snapshot publication
//! against stale `ui_visible == false` freezes across fullscreen/capsule hide-restore cycles.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use cbx_engine::{ClipboardService, CoreEngine, VaultService, ViewFilterState};
use cbx_model::{
    AppConfig, CapturedClipboardEvent, ClipboardPayload, FilterTab, VaultCategory, VaultEntryDraft,
    VaultUnlockPolicy,
};
use cbx_storage::{BlobStore, HistoryStore, OsSecretStore, VaultStore};

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(tag: &str) -> Result<Self, std::io::Error> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("cbx_ui_vis_{tag}_{}_{}", std::process::id(), id));
        std::fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn open_test_engine(
    root: &Path,
    passphrase: &[u8],
) -> Result<CoreEngine, Box<dyn std::error::Error>> {
    let blobs = Arc::new(BlobStore::new(root.join("blobs"))?);
    let store = HistoryStore::open(&root.join("history.db"), blobs)?;
    let service = ClipboardService::new(store);
    let vault_store = VaultStore::new(root.join("vault.db"));
    vault_store.set_lock_config(VaultUnlockPolicy::OncePerSession, 15);
    vault_store.init_with_passphrase(passphrase, None)?;
    let vault = VaultService::new(
        vault_store,
        Arc::new(OsSecretStore::local_file_only(root.to_path_buf())),
    );
    Ok(CoreEngine::new(service, vault, AppConfig::default())?)
}

#[test]
fn counterexample_hidden_fullscreen_cycle_never_freezes_tab_switch_or_vault_creation()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TempDirGuard::new("hidden_fullscreen_freeze")?;
    let mut engine = open_test_engine(dir.path(), b"FreezeGuardPass#2026")?;

    engine.create_text_item("alpha clipboard note", "", None)?;
    engine.create_text_item("beta clipboard note", "", None)?;
    engine.create_vault_entry(&VaultEntryDraft {
        title: "Google".to_owned(),
        username: "first@example.com".to_owned(),
        password: "secret-1".to_owned(),
        login_url: "https://accounts.google.com".to_owned(),
        category: VaultCategory::Work,
        totp_secret: String::new(),
        note: String::new(),
        auto_submit: true,
    })?;

    // 1. User visits Accounts tab (`clips` becomes empty while `total_clip_count == 2`).
    engine.set_filter(ViewFilterState {
        active_tab: FilterTab::Accounts,
        ..ViewFilterState::default()
    })?;
    let accounts_snap = engine.current_snapshot();
    assert!(accounts_snap.clips.is_empty());
    assert_eq!(accounts_snap.total_clip_count, 2);
    assert_eq!(accounts_snap.vault_rows.len(), 1);

    // 2. Fullscreen auto-hide triggers `set_ui_visible(false)`, then hover-expand returns without
    //    calling `set_ui_visible(true)` first.
    engine.set_ui_visible(false)?;

    // 3. Switching back to All and Text must immediately materialize real clips (never empty).
    engine.set_filter(ViewFilterState {
        active_tab: FilterTab::All,
        ..ViewFilterState::default()
    })?;
    let all_snap = engine.current_snapshot();
    assert_eq!(all_snap.active_tab, FilterTab::All);
    assert_eq!(all_snap.total_clip_count, 2);
    assert_eq!(all_snap.clips.len(), 2);

    engine.set_filter(ViewFilterState {
        active_tab: FilterTab::Text,
        ..ViewFilterState::default()
    })?;
    assert_eq!(engine.current_snapshot().clips.len(), 2);

    // 4. Even if hidden again, adding a vault account must publish immediately into the snapshot.
    engine.set_ui_visible(false)?;
    engine.create_vault_entry(&VaultEntryDraft {
        title: "GitHub".to_owned(),
        username: "second@example.com".to_owned(),
        password: "secret-2".to_owned(),
        login_url: "https://github.com/login".to_owned(),
        category: VaultCategory::Work,
        totp_secret: String::new(),
        note: String::new(),
        auto_submit: false,
    })?;
    assert_eq!(engine.current_snapshot().vault_rows.len(), 2);

    // 5. Passive background capture while hidden still defers snapshot rebuild, and re-issuing the
    //    identical `ViewFilterState` flushes the dirty snapshot immediately.
    engine.set_ui_visible(false)?;
    let rev_before_bg = engine.current_snapshot().revision;
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(1_800_000_000_000, |d| d.as_millis() as i64);
    let ingested = engine.ingest_event(CapturedClipboardEvent {
        payload: ClipboardPayload::Text {
            plain: "gamma captured while fullscreen".to_owned(),
        },
        native_formats: Vec::new(),
        source_app_name: Some("Browser".to_owned()),
        source_app_id: None,
        source_window_title: None,
        captured_at_ms: now_ms + 10_000,
    })?;
    assert!(ingested.is_some());
    assert_eq!(engine.current_snapshot().revision, rev_before_bg);

    engine.set_filter(ViewFilterState {
        active_tab: FilterTab::Text,
        ..ViewFilterState::default()
    })?;
    let flushed = engine.current_snapshot();
    assert_eq!(flushed.total_clip_count, 3);
    assert_eq!(flushed.clips.len(), 3);
    assert!(flushed.clips[0].preview_text.contains("gamma captured"));
    Ok(())
}

#[test]
fn prop_background_deferral_never_blocks_interactive_filters_or_vault_mutations()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TempDirGuard::new("prop_bg_vs_ui_snapshot")?;
    let mut engine = open_test_engine(dir.path(), b"PropSnapshotPass#2026")?;

    let tabs = [
        FilterTab::All,
        FilterTab::Favorites,
        FilterTab::Accounts,
        FilterTab::Text,
        FilterTab::Image,
        FilterTab::Code,
        FilterTab::Color,
        FilterTab::Files,
    ];
    let mut seed: u64 = 0x51A9_5407_2026_1213;
    let mut next_u64 = || {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        seed
    };

    let mut expected_clips: u64 = 0;
    let mut expected_vault: usize = 0;
    let mut ui_visible = true;
    let mut ts = 1_765_000_000_000_i64;

    for step in 0..80 {
        ts += 1_000;
        match next_u64() % 5 {
            0 => {
                ui_visible = false;
                engine.set_ui_visible(false)?;
            }
            1 => {
                // Background capture: defers snapshot publication iff `ui_visible == false`.
                let rev_before = engine.current_snapshot().revision;
                let id = engine.ingest_event(CapturedClipboardEvent {
                    payload: ClipboardPayload::Text {
                        plain: format!("bg-clip-{step}"),
                    },
                    native_formats: Vec::new(),
                    source_app_name: Some("Editor".to_owned()),
                    source_app_id: None,
                    source_window_title: None,
                    captured_at_ms: ts,
                })?;
                assert!(id.is_some());
                expected_clips += 1;
                if !ui_visible {
                    assert_eq!(engine.current_snapshot().revision, rev_before);
                } else {
                    assert_eq!(engine.current_snapshot().total_clip_count, expected_clips);
                }
            }
            2 => {
                // Interactive tab filter must always self-heal visibility and publish exact state.
                let tab = tabs[(next_u64() as usize) % tabs.len()];
                engine.set_filter(ViewFilterState {
                    active_tab: tab,
                    ..ViewFilterState::default()
                })?;
                ui_visible = true;
                let snap = engine.current_snapshot();
                assert_eq!(snap.active_tab, tab);
                assert_eq!(snap.total_clip_count, expected_clips);
                assert_eq!(snap.vault_rows.len(), expected_vault);
                if matches!(tab, FilterTab::All | FilterTab::Text) {
                    assert_eq!(snap.clips.len() as u64, expected_clips);
                } else if tab == FilterTab::Accounts {
                    assert!(snap.clips.is_empty());
                }
            }
            3 => {
                // Interactive vault creation must immediately surface in snapshot regardless of `ui_visible`.
                engine.create_vault_entry(&VaultEntryDraft {
                    title: format!("Site-{step}"),
                    username: format!("user-{step}@example.com"),
                    password: format!("pw-{step}"),
                    login_url: format!("https://site-{step}.example.com"),
                    category: VaultCategory::Work,
                    totp_secret: String::new(),
                    note: String::new(),
                    auto_submit: false,
                })?;
                expected_vault += 1;
                let snap = engine.current_snapshot();
                assert_eq!(snap.vault_rows.len(), expected_vault);
                assert_eq!(snap.total_clip_count, expected_clips);
            }
            _ => {
                ui_visible = true;
                engine.set_ui_visible(true)?;
                let snap = engine.current_snapshot();
                assert_eq!(snap.total_clip_count, expected_clips);
                assert_eq!(snap.vault_rows.len(), expected_vault);
            }
        }
    }
    Ok(())
}
