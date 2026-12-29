//! Transient `<= 300ms` clipboard flash-borrow denoising (`A -> B -> A`) and detailed ingestion
//! outcome tracking for [`crate::CoreEngine`].
//!
//! Selection-translate and quick-action utilities frequently borrow the system clipboard by saving
//! the user's current clipboard `A`, copying a temporary selection `B`, and restoring `A` within a
//! few hundred milliseconds. [`TransientBorrowTracker`] tracks the immediately preceding active
//! item alongside a newly created candidate item and authorizes retraction of `B` only when `A`
//! returns within [`TRANSIENT_BORROW_MAX_MS`] and `B` carries zero user-assigned metadata.

use cbx_domain::{ClipItemId, ClipSummary};
use cbx_storage::sha256_hex;

/// Maximum elapsed duration (`300ms`) between a newly created clipboard capture `B` and
/// restoration of the prior active item `A` (`A -> B -> A`) for `B` to be retracted automatically.
pub const TRANSIENT_BORROW_MAX_MS: i64 = 300;

/// Detailed persistence outcome produced by [`crate::clip_ops::ingest_event_detailed`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IngestEventOutcome {
    pub id: ClipItemId,
    /// `true` only when this capture inserted a fresh row (or resurrected a tombstoned row) rather
    /// than hitting or merging into an already-active history item.
    pub was_newly_created: bool,
    /// Optional SHA-256 hex digest of the exact untrimmed plain text for `Text` and `RichText` items.
    pub plain_sha256: Option<String>,
    pub captured_at_ms: i64,
}

/// Returns `true` iff `summary` carries zero user-assigned protection or enrichment attributes
/// and is therefore safe to retract as an ephemeral flash-borrowed capture.
pub fn is_safe_to_retract_transient(summary: &ClipSummary) -> bool {
    !summary.is_favorite
        && summary.pin_order.is_none()
        && summary.group_id.is_none()
        && summary.alias.is_empty()
        && summary.tags.is_empty()
        && summary.derived_text.is_none()
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TrackedActiveItem {
    id: ClipItemId,
    plain_sha256: Option<String>,
    timestamp_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CandidateTransientItem {
    id: ClipItemId,
    plain_sha256: Option<String>,
    captured_at_ms: i64,
}

/// Lightweight state machine tracking `(prev_active, candidate_transient)` across consecutive
/// clipboard captures so `A -> B -> A` flash borrows within [`TRANSIENT_BORROW_MAX_MS`] can be
/// cleanly retracted without ever touching pre-existing history items.
#[derive(Debug, Clone, Default)]
pub struct TransientBorrowTracker {
    prev: Option<TrackedActiveItem>,
    transient: Option<CandidateTransientItem>,
}

impl TransientBorrowTracker {
    pub const fn new() -> Self {
        Self {
            prev: None,
            transient: None,
        }
    }

    /// Clears both prior-item and transient-candidate slots.
    pub fn reset(&mut self) {
        self.prev = None;
        self.transient = None;
    }

    /// Seeds the prior active clipboard item at engine startup or full index reload.
    pub fn seed_initial_active(
        &mut self,
        id: ClipItemId,
        plain_sha256: Option<String>,
        timestamp_ms: i64,
    ) {
        self.prev = Some(TrackedActiveItem {
            id,
            plain_sha256,
            timestamp_ms,
        });
        self.transient = None;
    }

    /// Records a user-initiated text item creation or edit as the latest active item, clearing any
    /// pending flash-borrow candidate.
    pub fn record_direct_active_mutation(
        &mut self,
        id: ClipItemId,
        plain_text: Option<&str>,
        timestamp_ms: i64,
    ) {
        let plain_sha256 = plain_text
            .filter(|s| !s.is_empty())
            .map(|s| sha256_hex(s.as_bytes()));
        self.prev = Some(TrackedActiveItem {
            id,
            plain_sha256,
            timestamp_ms,
        });
        self.transient = None;
    }

    /// Removes references to `deleted_id` when an item is explicitly deleted.
    pub fn forget_item(&mut self, deleted_id: ClipItemId) {
        if self.transient.as_ref().is_some_and(|t| t.id == deleted_id) {
            self.transient = None;
        }
        if self.prev.as_ref().is_some_and(|p| p.id == deleted_id) {
            self.prev = self.transient.take().map(|t| TrackedActiveItem {
                id: t.id,
                plain_sha256: t.plain_sha256,
                timestamp_ms: t.captured_at_ms,
            });
        }
    }

    /// When a candidate transient item is currently active within [`TRANSIENT_BORROW_MAX_MS`] and
    /// the prior active item had a known plain-text SHA-256 digest distinct from the transient
    /// item's digest, returns `(prev_id, prev_plain_sha256)` so plain-only restorations of a prior
    /// `RichText` item can rebind directly to `prev_id` without downgrading or creating duplicates.
    pub fn revert_plain_target(&self, incoming_captured_at_ms: i64) -> Option<(ClipItemId, &str)> {
        let prev = self.prev.as_ref()?;
        let trans = self.transient.as_ref()?;
        if prev.id == trans.id
            || !within_borrow_window(trans.captured_at_ms, incoming_captured_at_ms)
        {
            return None;
        }
        let prev_hash = prev.plain_sha256.as_deref()?;
        if trans.plain_sha256.as_deref() == Some(prev_hash) {
            return None;
        }
        Some((prev.id, prev_hash))
    }

    /// Advances the tracker with a completed ingestion outcome, returning `Some(transient_id)`
    /// iff `outcome` restored the pre-borrow item `prev.id` within [`TRANSIENT_BORROW_MAX_MS`].
    pub fn observe_ingest(&mut self, outcome: &IngestEventOutcome) -> Option<ClipItemId> {
        if let (Some(prev), Some(trans)) = (self.prev.clone(), self.transient.clone()) {
            // Progressive multi-step format enrichment on the same candidate transient item `B`:
            // keep `prev` (`A`) and `trans.captured_at_ms` intact so subsequent `-> A` still retracts `B`.
            if outcome.id == trans.id {
                self.transient = Some(CandidateTransientItem {
                    id: trans.id,
                    plain_sha256: outcome.plain_sha256.clone().or(trans.plain_sha256),
                    captured_at_ms: trans.captured_at_ms,
                });
                return None;
            }

            if outcome.id == prev.id && trans.id != prev.id {
                let merged_hash = outcome.plain_sha256.clone().or(prev.plain_sha256);
                self.prev = Some(TrackedActiveItem {
                    id: prev.id,
                    plain_sha256: merged_hash,
                    timestamp_ms: outcome.captured_at_ms,
                });
                self.transient = None;

                if within_borrow_window(trans.captured_at_ms, outcome.captured_at_ms) {
                    return Some(trans.id);
                }
                return None;
            }

            // A third distinct item `C` arrived (`A -> B -> C`): `B` was a genuine copy, so
            // promote `B` to `prev` and evaluate `C` as the next potential transient candidate.
            let promoted_b = TrackedActiveItem {
                id: trans.id,
                plain_sha256: trans.plain_sha256,
                timestamp_ms: trans.captured_at_ms,
            };
            if outcome.was_newly_created && outcome.id != promoted_b.id {
                self.prev = Some(promoted_b);
                self.transient = Some(CandidateTransientItem {
                    id: outcome.id,
                    plain_sha256: outcome.plain_sha256.clone(),
                    captured_at_ms: outcome.captured_at_ms,
                });
            } else {
                self.prev = Some(TrackedActiveItem {
                    id: outcome.id,
                    plain_sha256: outcome.plain_sha256.clone(),
                    timestamp_ms: outcome.captured_at_ms,
                });
                self.transient = None;
            }
            return None;
        }

        if let Some(prev) = self.prev.clone() {
            if outcome.was_newly_created && outcome.id != prev.id {
                self.transient = Some(CandidateTransientItem {
                    id: outcome.id,
                    plain_sha256: outcome.plain_sha256.clone(),
                    captured_at_ms: outcome.captured_at_ms,
                });
                return None;
            }

            let merged_hash = if outcome.id == prev.id {
                outcome.plain_sha256.clone().or(prev.plain_sha256)
            } else {
                outcome.plain_sha256.clone()
            };
            self.prev = Some(TrackedActiveItem {
                id: outcome.id,
                plain_sha256: merged_hash,
                timestamp_ms: outcome.captured_at_ms,
            });
            self.transient = None;
            return None;
        }

        self.prev = Some(TrackedActiveItem {
            id: outcome.id,
            plain_sha256: outcome.plain_sha256.clone(),
            timestamp_ms: outcome.captured_at_ms,
        });
        self.transient = None;
        None
    }
}

const fn within_borrow_window(transient_captured_at_ms: i64, revert_captured_at_ms: i64) -> bool {
    revert_captured_at_ms >= transient_captured_at_ms
        && revert_captured_at_ms.saturating_sub(transient_captured_at_ms) <= TRANSIENT_BORROW_MAX_MS
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use cbx_domain::{
        AppConfig, CapturedClipboardEvent, CapturedNativeFormat, ClipKind, ClipboardPayload,
        FilterTab, OsKind, SecretStore, StorageError,
    };
    use cbx_storage::{BlobStore, HistoryStore, VaultStore};
    use proptest::collection::vec as prop_vec;
    use proptest::test_runner::{Config, TestCaseError, TestRunner};
    use zeroize::Zeroizing;

    use super::*;
    use crate::{ClipboardCoalescer, CoalesceDecision, CoreEngine, VaultService};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(label: &str) -> std::io::Result<Self> {
            let path = std::env::temp_dir().join(format!(
                "cbx_ingest_coalesce_{label}_{}_{}",
                std::process::id(),
                rand::random::<u64>()
            ));
            fs::create_dir_all(&path)?;
            Ok(Self { path })
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    struct DummySecretStore;

    impl SecretStore for DummySecretStore {
        fn get_or_create_master_key(&self) -> Result<Zeroizing<Vec<u8>>, StorageError> {
            Ok(Zeroizing::new(vec![0x5A; 32]))
        }

        fn save_vault_trusted_dek(&self, _: &[u8]) -> Result<(), StorageError> {
            Ok(())
        }

        fn load_vault_trusted_dek(&self) -> Result<Option<Zeroizing<Vec<u8>>>, StorageError> {
            Ok(None)
        }

        fn clear_vault_trusted_dek(&self) -> Result<(), StorageError> {
            Ok(())
        }
    }

    fn make_engine(label: &str) -> Result<(TempDirGuard, CoreEngine), Box<dyn std::error::Error>> {
        let dir = TempDirGuard::new(label)?;
        let blobs = BlobStore::new(dir.path().join("blobs"))?;
        let history = HistoryStore::open(&dir.path().join("history.db"), Arc::new(blobs))?;
        let vault = VaultService::new(
            VaultStore::new(dir.path().join("vault.db")),
            Arc::new(DummySecretStore),
        );
        let engine = CoreEngine::new(history, vault, AppConfig::default())?;
        Ok((dir, engine))
    }

    #[test]
    fn admitted_ingest_survives_concurrent_shutdown_before_publication() -> TestResult {
        use crate::actor_queue::{EngineTaskClass, WorkEnvelope};
        use crate::{CoreEngineActor, EngineCommand};
        use std::time::Duration;

        let (_dir, engine) = make_engine("closing")?;
        let store = engine.store().clone();
        let actor = CoreEngineActor::spawn(engine)?;
        let permit = actor.work_tx.load_full().ok_or("admission closed")?;
        actor.send(EngineCommand::Shutdown)?;
        assert!(actor.send(EngineCommand::Task(Box::new(|_| {}))).is_err());
        let (done, joined) = crossbeam_channel::bounded(1);
        let closing = actor.clone();
        let waiter = std::thread::spawn(move || {
            closing.shutdown();
            let _ = done.send(());
        });
        let early = joined.recv_timeout(Duration::from_millis(150));
        let (tx, rx) = crossbeam_channel::bounded(1);
        let result = actor.accounting.publish_admitted(
            permit,
            WorkEnvelope {
                class: EngineTaskClass::InteractiveWrite,
                estimated_bytes: 256,
                cancel_gen: 0,
                task: Box::new(move |engine, reservation| {
                    let outcome = engine.ingest_event(text_event(
                        "late publication",
                        Some("Editor"),
                        1_700_000_000_000,
                    ));
                    let _ = reservation.reply(tx, outcome);
                }),
            },
        );
        waiter.join().map_err(|_| "shutdown thread panicked")?;
        assert!(matches!(
            early,
            Err(crossbeam_channel::RecvTimeoutError::Timeout)
        ));
        assert_eq!(result, Ok(()));
        assert!(rx.recv_timeout(Duration::from_secs(2))??.is_some());
        assert_eq!(store.clips().total_count()?, 1);
        assert_eq!(actor.queue_metrics().work_current_depth, 0);
        assert_eq!(actor.queue_metrics().work_current_bytes, 0);
        Ok(())
    }

    fn text_event(plain: &str, app: Option<&str>, ts: i64) -> CapturedClipboardEvent {
        CapturedClipboardEvent {
            payload: ClipboardPayload::Text {
                plain: plain.to_owned(),
            },
            native_formats: Vec::new(),
            source_app_name: app.map(str::to_owned),
            source_app_id: None,
            source_window_title: None,
            captured_at_ms: ts,
        }
    }

    fn fingerprint_for_coalescer(payload: &ClipboardPayload) -> String {
        match payload {
            ClipboardPayload::Text { plain } => format!("t:{}", sha256_hex(plain.as_bytes())),
            ClipboardPayload::RichText { plain, html, rtf } => {
                format!(
                    "r:{}:{:?}:{:?}",
                    sha256_hex(plain.as_bytes()),
                    html.as_deref(),
                    rtf.as_deref()
                )
            }
            ClipboardPayload::Image { png_bytes, .. } => format!("i:{}", sha256_hex(png_bytes)),
            ClipboardPayload::Files { paths } => format!("f:{}", paths.join("\n")),
        }
    }

    #[test]
    fn counterexample_flash_borrow_a_b_a_within_300ms_retracts_b_across_coalescer_and_richtext()
    -> TestResult {
        let (_dir, mut engine) = make_engine("flash_retract")?;
        let mut coalescer = ClipboardCoalescer::default(); // duplicate_window_ms = 350

        let mut dispatch = |ev: CapturedClipboardEvent,
                            eng: &mut CoreEngine|
         -> Result<Option<ClipItemId>, Box<dyn std::error::Error>> {
            let fp = fingerprint_for_coalescer(&ev.payload);
            if coalescer.evaluate(&fp, ev.source_app_name.as_deref(), ev.captured_at_ms)
                == CoalesceDecision::DropDuplicate
            {
                return Ok(None);
            }
            Ok(eng.ingest_event(ev)?)
        };

        // 1. Classic `A(t=1000) -> B(t=1050) -> A(t=1180)` where `1180 - 1000 = 180ms < 350ms`
        //    duplicate window and `1180 - 1050 = 130ms <= 300ms` flash-borrow window.
        let id_a = dispatch(
            text_event("original-clip-A", Some("Editor"), 1_000),
            &mut engine,
        )?
        .ok_or("expected A ingested")?;
        let id_b = dispatch(
            text_event("transient-lookup-word-B", Some("Bob"), 1_050),
            &mut engine,
        )?
        .ok_or("expected B ingested")?;
        assert_ne!(id_a, id_b);
        assert_eq!(engine.current_snapshot().total_clip_count, 2);

        let id_revert = dispatch(
            text_event("original-clip-A", Some("Bob"), 1_180),
            &mut engine,
        )?
        .ok_or("expected A revert to pass coalescer")?;
        assert_eq!(id_revert, id_a);
        assert_eq!(engine.current_snapshot().total_clip_count, 1);
        assert_eq!(engine.current_snapshot().clips.len(), 1);
        assert_eq!(engine.current_snapshot().clips[0].id, id_a);
        assert!(engine.store().clips().get_item(id_b).is_err());
        assert!(!engine.hot_index().contains(id_b));
        engine.verify_hot_index_matches_sqlite()?;

        // 2. Prior `A` is `RichText` while the translator utility restores plain-only `Text` within 300ms:
        //    `B` must be retracted AND `A` must remain `RichText` without creating a downgraded `Text` row!
        let id_rich_a = dispatch(
            CapturedClipboardEvent {
                payload: ClipboardPayload::RichText {
                    plain: "  formatted_headline  ".to_owned(),
                    html: Some("<h1>  formatted_headline  </h1>".to_owned()),
                    rtf: None,
                },
                native_formats: Vec::new(),
                source_app_name: Some("Browser".to_owned()),
                source_app_id: None,
                source_window_title: None,
                captured_at_ms: 5_000,
            },
            &mut engine,
        )?
        .ok_or("expected RichText A")?;

        let id_trans_2 = dispatch(
            text_event("ephemeral-word-2", Some("Pot"), 8_000),
            &mut engine,
        )?
        .ok_or("expected ephemeral word 2")?;
        let id_rich_revert = dispatch(
            text_event("  formatted_headline  ", Some("Pot"), 8_300), // Exact 300ms boundary!
            &mut engine,
        )?
        .ok_or("expected plain revert of RichText A")?;

        assert_eq!(id_rich_revert, id_rich_a);
        assert!(engine.store().clips().get_item(id_trans_2).is_err());
        assert_eq!(
            engine.store().clips().get_item(id_rich_a)?.summary.kind,
            ClipKind::RichText
        );
        assert_eq!(engine.current_snapshot().total_clip_count, 2); // Only `id_a` and `id_rich_a`
        engine.verify_hot_index_matches_sqlite()?;

        // 3. Multi-step `B` (`B_text` -> `B_rich`) followed by restoration of `A` within 300ms
        //    still retracts `B` cleanly.
        let id_trans_3_t = dispatch(
            text_event("two-step-ephemeral", Some("Browser"), 12_000),
            &mut engine,
        )?
        .ok_or("expected step-1 B")?;
        let id_trans_3_r = dispatch(
            CapturedClipboardEvent {
                payload: ClipboardPayload::RichText {
                    plain: "two-step-ephemeral".to_owned(),
                    html: Some("<span>two-step-ephemeral</span>".to_owned()),
                    rtf: None,
                },
                native_formats: Vec::new(),
                source_app_name: Some("Browser".to_owned()),
                source_app_id: None,
                source_window_title: None,
                captured_at_ms: 12_040,
            },
            &mut engine,
        )?
        .ok_or("expected step-2 B merge")?;
        assert_eq!(id_trans_3_t, id_trans_3_r);

        let id_revert_after_two_step = dispatch(
            text_event("  formatted_headline  ", Some("Pot"), 12_220),
            &mut engine,
        )?
        .ok_or("expected revert after two-step B")?;
        assert_eq!(id_revert_after_two_step, id_rich_a);
        assert!(engine.store().clips().get_item(id_trans_3_t).is_err());
        engine.verify_hot_index_matches_sqlite()?;

        Ok(())
    }

    #[test]
    fn counterexample_flash_borrow_never_deletes_preexisting_expired_or_protected_items()
    -> TestResult {
        let (_dir, mut engine) = make_engine("flash_preserve_guards")?;
        let grp = engine.create_group("KeepGroup")?;

        // Seed an old history item `OldB` and current active item `A`.
        let id_old_b = engine
            .ingest_event(text_event("historical-existing-B", Some("Notes"), 1_000))?
            .ok_or("expected historical B")?;
        let id_a = engine
            .ingest_event(text_event("active-anchor-A", Some("Editor"), 2_000))?
            .ok_or("expected anchor A")?;

        // Case 1: `A -> OldB (pre-existing, was_newly_created == false) -> A` within 100ms:
        //         `OldB` MUST NOT be deleted!
        let hit_old_b = engine
            .ingest_event(text_event("historical-existing-B", Some("Bob"), 3_000))?
            .ok_or("expected hit on OldB")?;
        assert_eq!(hit_old_b, id_old_b);
        let _ = engine.ingest_event(text_event("active-anchor-A", Some("Bob"), 3_100))?;
        assert!(engine.store().clips().get_item(id_old_b).is_ok());
        assert!(engine.hot_index().contains(id_old_b));

        // Case 2: `A -> LateB (new) -> A` after 301ms (> 300ms): `LateB` MUST be preserved!
        let id_late_b = engine
            .ingest_event(text_event("slow-copy-301ms", Some("Bob"), 5_000))?
            .ok_or("expected LateB")?;
        let _ = engine.ingest_event(text_event("active-anchor-A", Some("Bob"), 5_301))?;
        assert!(engine.store().clips().get_item(id_late_b).is_ok());
        assert!(engine.hot_index().contains(id_late_b));

        // Case 3: Each user protection attribute (favorite, top-pin, group, alias, tag, derived_text)
        //         blocks retraction even within 80ms!
        for mode in 0..6u8 {
            let base_ts = 10_000 + i64::from(mode) * 1_000;
            let _ = engine.ingest_event(text_event("active-anchor-A", Some("Editor"), base_ts))?;
            let id_protected = engine
                .ingest_event(text_event(
                    &format!("protected-transient-{mode}"),
                    Some("Bob"),
                    base_ts + 40,
                ))?
                .ok_or("expected protected transient")?;

            match mode {
                0 => {
                    let _ = engine.toggle_favorite(id_protected)?;
                }
                1 => {
                    let _ = engine.pin_item(id_protected)?;
                }
                2 => {
                    engine.assign_group(id_protected, Some(grp))?;
                }
                3 => {
                    engine.update_alias(id_protected, "saved note")?;
                }
                4 => {
                    engine
                        .store()
                        .taxonomy()
                        .add_item_tag(id_protected, "keep", base_ts + 50)?;
                    engine.reload_from_storage()?;
                    // Re-establish `A -> protected` sequence check directly on storage metadata:
                }
                _ => {
                    engine.set_derived_text(id_protected, Some("clean-derived"))?;
                }
            }

            let _ =
                engine.ingest_event(text_event("active-anchor-A", Some("Bob"), base_ts + 100))?;
            assert!(
                engine.store().clips().get_item(id_protected).is_ok(),
                "protected item mode={mode} must never be retracted"
            );
            assert!(
                engine.hot_index().contains(id_protected),
                "protected item mode={mode} must remain in HotIndex"
            );
            let _ = id_a;
            engine.verify_hot_index_matches_sqlite()?;
        }

        Ok(())
    }

    #[test]
    fn counterexample_engine_progressive_same_plain_merge_keeps_metadata_indentation_and_hot_index()
    -> TestResult {
        let (_dir, mut engine) = make_engine("engine_progressive_merge")?;
        let grp = engine.create_group("CodeVault")?;

        let raw_code = "  pub fn add(a: i32, b: i32) -> i32 {\n      a + b\n  }\n";
        let id1 = engine
            .ingest_event(CapturedClipboardEvent {
                payload: ClipboardPayload::Text {
                    plain: raw_code.to_owned(),
                },
                native_formats: vec![CapturedNativeFormat {
                    os_kind: OsKind::Windows,
                    format_name: "IDE.FoldState".to_owned(),
                    bytes: vec![1, 2, 3],
                }],
                source_app_name: Some("RustRover".to_owned()),
                source_app_id: None,
                source_window_title: None,
                captured_at_ms: 20_000,
            })?
            .ok_or("expected initial plain code item")?;

        engine.toggle_favorite(id1)?;
        engine.pin_item(id1)?;
        engine.assign_group(id1, Some(grp))?;
        engine.update_alias(id1, "adder")?;
        engine.set_derived_text(id1, Some("derived_adder_symbol"))?;

        // Step 2 arrives 95ms later with RichText HTML + RTF + another NativeRaw stream.
        let id2 = engine
            .ingest_event(CapturedClipboardEvent {
                payload: ClipboardPayload::RichText {
                    plain: raw_code.to_owned(),
                    html: Some("<pre>  pub fn add(a: i32, b: i32) -&gt; i32</pre>".to_owned()),
                    rtf: Some("{\\rtf1 pub fn add}".to_owned()),
                },
                native_formats: vec![CapturedNativeFormat {
                    os_kind: OsKind::Windows,
                    format_name: "IDE.ColorTheme".to_owned(),
                    bytes: vec![9, 8],
                }],
                source_app_name: Some("rustrover".to_owned()),
                source_app_id: None,
                source_window_title: None,
                captured_at_ms: 20_095,
            })?
            .ok_or("expected merged RichText item")?;

        assert_eq!(id1, id2);
        assert_eq!(engine.current_snapshot().total_clip_count, 1);
        engine.verify_hot_index_matches_sqlite()?;

        let hot_sum = engine
            .hot_index()
            .get_summary(id1)
            .ok_or("expected item in HotIndex")?;
        assert_eq!(hot_sum.kind, ClipKind::RichText);
        assert!(hot_sum.is_favorite);
        assert_eq!(hot_sum.pin_order, Some(1));
        assert_eq!(hot_sum.group_id, Some(grp));
        assert_eq!(hot_sum.alias, "adder");
        assert_eq!(
            hot_sum.derived_text.as_deref(),
            Some("derived_adder_symbol")
        );
        assert!(hot_sum.has_native_formats);

        // Searching `derived_text` via `CoreEngine` (`HotIndex` complete mirror) hits `id1`!
        let derived_hits = engine.query_summaries_hybrid(
            FilterTab::All,
            None,
            "derived_adder_symbol",
            None,
            10,
        )?;
        assert_eq!(derived_hits.len(), 1);
        assert_eq!(derived_hits[0].id, id1);

        // Clearing `derived_text` exposes the lossless untrimmed code + merged HTML/RTF + 2 native streams.
        engine.set_derived_text(id1, None)?;
        let batch = engine.load_write_batch(id1, false, Some(OsKind::Windows))?;
        assert_eq!(
            batch.primary,
            ClipboardPayload::RichText {
                plain: raw_code.to_owned(),
                html: Some("<pre>  pub fn add(a: i32, b: i32) -&gt; i32</pre>".to_owned()),
                rtf: Some("{\\rtf1 pub fn add}".to_owned()),
            }
        );
        assert_eq!(batch.native_formats.len(), 2);

        Ok(())
    }

    #[test]
    fn proptest_flash_borrow_and_progressive_merge_keep_hot_index_and_protected_items_intact()
    -> TestResult {
        let mut cfg = Config::with_cases(24);
        cfg.failure_persistence = None;
        let mut runner = TestRunner::new(cfg);

        // Steps: (action_kind, slot, delta_ms_bucket, protect_kind)
        let strategy = prop_vec((0u8..6, 0u8..12, 0u8..5, 0u8..6), 24..48);

        runner
            .run(&strategy, |steps| {
                let (_dir, mut engine) = make_engine("prop_flash_merge")
                    .map_err(|e| TestCaseError::fail(e.to_string()))?;
                let grp = engine
                    .create_group("PropProtected")
                    .map_err(|e| TestCaseError::fail(e.to_string()))?;

                // Pre-seed 3 permanent historical items that must never be deleted by flash-borrow denoising.
                let mut must_survive: BTreeSet<ClipItemId> = BTreeSet::new();
                let mut clock = 1_000i64;
                for h_idx in 0..3u8 {
                    clock += 500;
                    let id = engine
                        .ingest_event(text_event(
                            &format!("permanent_history_{h_idx}"),
                            Some("SeedApp"),
                            clock,
                        ))
                        .map_err(|e| TestCaseError::fail(e.to_string()))?
                        .ok_or_else(|| TestCaseError::fail("seed ingest returned None"))?;
                    must_survive.insert(id);
                }

                // Advance past the 300ms transient borrow window so all 3 seeded records are
                // established historical entries rather than an in-flight borrow candidate.
                clock += 1_000;

                let mut unique_seq = 0u32;
                for (action, slot, delta_bucket, protect_kind) in steps {
                    let delta_ms = match delta_bucket {
                        0 => 40,
                        1 => 180,
                        2 => 300,
                        3 => 305,
                        _ => 700,
                    };
                    clock += delta_ms;

                    match action {
                        0 => {
                            // Copy one of the pre-seeded historical entries.
                            let h_idx = slot % 3;
                            let _ = engine
                                .ingest_event(text_event(
                                    &format!("permanent_history_{h_idx}"),
                                    Some("Editor"),
                                    clock,
                                ))
                                .map_err(|e| TestCaseError::fail(e.to_string()))?;
                        }
                        1 => {
                            // Copy a brand-new unique item (potential transient candidate).
                            unique_seq += 1;
                            let id_opt = engine
                                .ingest_event(text_event(
                                    &format!("  fresh_unique_{unique_seq}  "),
                                    Some("Translator"),
                                    clock,
                                ))
                                .map_err(|e| TestCaseError::fail(e.to_string()))?;
                            if let Some(new_id) = id_opt
                                && protect_kind < 3
                            {
                                match protect_kind {
                                    0 => {
                                        let _ = engine.toggle_favorite(new_id);
                                    }
                                    1 => {
                                        let _ = engine.assign_group(new_id, Some(grp));
                                    }
                                    _ => {
                                        let _ = engine.update_alias(new_id, "keep");
                                    }
                                }
                                must_survive.insert(new_id);
                            }
                        }
                        2 => {
                            // Progressive Text -> RichText pair on pooled slot.
                            let plain = format!("    pooled_code_slot_{slot}\n");
                            let _ = engine
                                .ingest_event(text_event(&plain, Some("IDE"), clock))
                                .map_err(|e| TestCaseError::fail(e.to_string()))?;
                            clock += 60;
                            let _ = engine
                                .ingest_event(CapturedClipboardEvent {
                                    payload: ClipboardPayload::RichText {
                                        plain,
                                        html: Some("<code>pooled</code>".to_owned()),
                                        rtf: None,
                                    },
                                    native_formats: Vec::new(),
                                    source_app_name: Some("ide".to_owned()),
                                    source_app_id: None,
                                    source_window_title: None,
                                    captured_at_ms: clock,
                                })
                                .map_err(|e| TestCaseError::fail(e.to_string()))?;
                        }
                        3 => {
                            // Explicit `A -> B -> A` sequence with variable borrow duration.
                            let anchor = format!("permanent_history_{}", slot % 3);
                            let _ = engine
                                .ingest_event(text_event(&anchor, Some("Editor"), clock))
                                .map_err(|e| TestCaseError::fail(e.to_string()))?;
                            clock += 50;
                            unique_seq += 1;
                            let b_id = engine
                                .ingest_event(text_event(
                                    &format!("borrow_word_{unique_seq}"),
                                    Some("Bob"),
                                    clock,
                                ))
                                .map_err(|e| TestCaseError::fail(e.to_string()))?
                                .ok_or_else(|| TestCaseError::fail("expected borrow_word id"))?;
                            let borrow_dur = if delta_bucket <= 2 { 120 } else { 340 };
                            clock += borrow_dur;
                            let _ = engine
                                .ingest_event(text_event(&anchor, Some("Bob"), clock))
                                .map_err(|e| TestCaseError::fail(e.to_string()))?;
                            if borrow_dur > TRANSIENT_BORROW_MAX_MS {
                                must_survive.insert(b_id);
                            }
                        }
                        _ => {
                            // Pooled ordinary copy.
                            let plain = format!("    pooled_code_slot_{slot}\n");
                            let id_opt = engine
                                .ingest_event(text_event(&plain, Some("IDE"), clock))
                                .map_err(|e| TestCaseError::fail(e.to_string()))?;
                            if let Some(id) = id_opt
                                && protect_kind == 0
                            {
                                let _ = engine.set_derived_text(id, Some("prop_derived_token"));
                                must_survive.insert(id);
                            }
                        }
                    }

                    engine
                        .verify_hot_index_matches_sqlite()
                        .map_err(|e| TestCaseError::fail(e.to_string()))?;

                    for &protected_id in &must_survive {
                        if engine.store().clips().get_item(protected_id).is_err() {
                            return Err(TestCaseError::fail(format!(
                                "must-survive item {protected_id:?} was unexpectedly deleted!"
                            )));
                        }
                    }
                }

                Ok(())
            })
            .map_err(|e| std::io::Error::other(e.to_string()))?;

        Ok(())
    }
}
