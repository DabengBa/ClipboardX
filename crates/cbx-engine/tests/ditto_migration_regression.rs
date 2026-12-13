//! Regression suite for Ditto SQLite migration covering fractional sticky columns,
//! group pinning, mixed clipboard formats, read-only source guarantees, idempotent
//! SHA-256 deduplication, and corrupted database error handling.

use std::collections::BTreeSet;
use std::fs;
use std::io::Cursor;
use std::path::Path;
use std::sync::Arc;
mod common;
use common::TempDirGuard;

use cbx_engine::{ClipboardService, import_ditto_database};
use cbx_model::{ClipKind, ClipboardPayload, ClipboardXError, FilterTab, StorageError};
use cbx_storage::HistoryStore;
use cbx_storage::{BlobStore, sha256_hex};
use image::{ImageFormat, Rgba, RgbaImage};
use rusqlite::{Connection, params};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn open_fresh_history_store(dir: &Path) -> Result<HistoryStore, Box<dyn std::error::Error>> {
    let blobs = BlobStore::new(dir.join("blobs"))?;
    let store = HistoryStore::open(&dir.join("history.db"), Arc::new(blobs))?;
    Ok(store)
}

fn init_ditto_schema(conn: &Connection) -> Result<(), rusqlite::Error> {
    conn.execute_batch(
        "CREATE TABLE Main (
            lID INTEGER PRIMARY KEY,
            lDate INTEGER,
            mText TEXT,
            lShortCut INTEGER,
            lDontAutoDelete INTEGER,
            bIsGroup INTEGER,
            lParentID INTEGER,
            QuickPasteText TEXT,
            stickyPosition REAL,
            stickyClipOrder REAL,
            stickyClipGroupOrder REAL,
            lastPasteDate INTEGER
        );
        CREATE TABLE Data (
            lID INTEGER PRIMARY KEY AUTOINCREMENT,
            lParentID INTEGER,
            strClipBoardFormat TEXT,
            ooData BLOB
        );",
    )
}

fn encode_utf16le_nul(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity((s.len() + 1) * 2);
    for unit in s.encode_utf16() {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn make_png(width: u32, height: u32, rgba: [u8; 4]) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let mut img = RgbaImage::new(width, height);
    for px in img.pixels_mut() {
        *px = Rgba(rgba);
    }
    let mut buf = Vec::new();
    img.write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)?;
    Ok(buf)
}

fn make_cf_dib(width: u32, height: u32, rgba: [u8; 4]) -> Vec<u8> {
    let pixel_bytes = width.saturating_mul(height).saturating_mul(4);
    let mut dib = Vec::with_capacity(40 + pixel_bytes as usize);
    // 40-byte Win32 BITMAPINFOHEADER (32-bit BI_RGB BGRA, no BITMAPFILEHEADER).
    dib.extend_from_slice(&40u32.to_le_bytes());
    dib.extend_from_slice(&(width as i32).to_le_bytes());
    dib.extend_from_slice(&(height as i32).to_le_bytes());
    dib.extend_from_slice(&1u16.to_le_bytes());
    dib.extend_from_slice(&32u16.to_le_bytes());
    dib.extend_from_slice(&0u32.to_le_bytes());
    dib.extend_from_slice(&pixel_bytes.to_le_bytes());
    dib.extend_from_slice(&0i32.to_le_bytes());
    dib.extend_from_slice(&0i32.to_le_bytes());
    dib.extend_from_slice(&0u32.to_le_bytes());
    dib.extend_from_slice(&0u32.to_le_bytes());
    for _ in 0..width.saturating_mul(height) {
        dib.extend_from_slice(&[rgba[2], rgba[1], rgba[0], rgba[3]]);
    }
    dib
}

#[test]
fn property_ditto_favorites_match_any_positive_sticky_column_or_retention_flag() -> TestResult {
    let tmp = TempDirGuard::new("sticky_product")?;
    let source = tmp.path().join("Ditto.db");
    let mut expected = BTreeSet::new();
    let mut count = 0;
    {
        let mut conn = Connection::open(&source)?;
        init_ditto_schema(&conn)?;
        let tx = conn.transaction()?;
        let ranks = [-2147483647.0, -0.25, 0.0, 0.25, 2.75];
        for position in ranks {
            for order in ranks {
                for group in ranks {
                    for retain in [false, true] {
                        count += 1;
                        let text = format!("sticky-{count}");
                        tx.execute(
                            "INSERT INTO Main (lID, lDate, mText, bIsGroup, lParentID, lDontAutoDelete,
                             stickyPosition, stickyClipOrder, stickyClipGroupOrder)
                             VALUES (?1, 1731000000, ?2, 0, -1, ?3, ?4, ?5, ?6)",
                            params![i64::try_from(count)?, text, retain, position, order, group],
                        )?;
                        if retain || [position, order, group].iter().any(|&rank| rank > 0.0) {
                            expected.insert(text);
                        }
                    }
                }
            }
        }
        tx.commit()?;
    }
    let store = open_fresh_history_store(tmp.path())?;
    assert_eq!(
        import_ditto_database(&store, &source)?.imported_items,
        count
    );
    let rows = ClipboardService::new(store).query_summaries(
        FilterTab::Favorites,
        None,
        "",
        false,
        count,
    )?;
    let actual: BTreeSet<_> = rows.into_iter().map(|row| row.preview_text).collect();
    assert_eq!(actual, expected);
    Ok(())
}

#[test]
fn regression_real_sticky_columns_and_group_pinning_to_favorites() -> TestResult {
    let tmp = TempDirGuard::new("sticky_real")?;
    let ditto_path = tmp.path().join("Ditto.db");

    {
        let conn = Connection::open(&ditto_path)?;
        init_ditto_schema(&conn)?;

        // Two groups with negative REAL sentinel values.
        conn.execute(
            "INSERT INTO Main (lID, lDate, mText, lDontAutoDelete, bIsGroup, lParentID, QuickPasteText, stickyPosition, stickyClipOrder, stickyClipGroupOrder, lastPasteDate)
             VALUES (1, 1731000000, 'Ops Commands', 0, 1, -1, '', 0.0, -2147483647.0, -2147483647.0, 0)",
            [],
        )?;
        conn.execute(
            "INSERT INTO Main (lID, lDate, mText, lDontAutoDelete, bIsGroup, lParentID, QuickPasteText, stickyPosition, stickyClipOrder, stickyClipGroupOrder, lastPasteDate)
             VALUES (2, 1731000010, 'Scratch', 0, 1, -1, '', 0.0, 0.0, 0.0, 0)",
            [],
        )?;

        // 1) Fractional positive stickyClipOrder (0.25): must not truncate to 0, must become favorite.
        conn.execute(
            "INSERT INTO Main (lID, lDate, mText, lDontAutoDelete, bIsGroup, lParentID, QuickPasteText, stickyPosition, stickyClipOrder, stickyClipGroupOrder, lastPasteDate)
             VALUES (101, 1731000100, 'fractional-sticky-order', 0, 0, -1, 'frac-pin', 0.0, 0.25, -2147483647.0, 1731000150)",
            [],
        )?;

        // 2) Group-pinned clip: stickyClipOrder is negative sentinel, stickyClipGroupOrder is positive REAL -> favorite + group 1.
        conn.execute(
            "INSERT INTO Main (lID, lDate, mText, lDontAutoDelete, bIsGroup, lParentID, QuickPasteText, stickyPosition, stickyClipOrder, stickyClipGroupOrder, lastPasteDate)
             VALUES (102, 1731000200, 'kubectl get pods -A', 0, 0, 1, 'k8s-pods', 0.0, -2147483647.0, 2.75, 1731000250)",
            [],
        )?;

        // 3) lDontAutoDelete = 1 with zero/negative sticky floats -> favorite.
        conn.execute(
            "INSERT INTO Main (lID, lDate, mText, lDontAutoDelete, bIsGroup, lParentID, QuickPasteText, stickyPosition, stickyClipOrder, stickyClipGroupOrder, lastPasteDate)
             VALUES (103, 1731000300, 'dont-auto-delete-item', 1, 0, 1, 'keep-me', 0.0, 0.0, -1.5, 0)",
            [],
        )?;

        // 4) Dynamic SQLite TEXT numeric stored in REAL column -> favorite without type error.
        conn.execute(
            "INSERT INTO Main (lID, lDate, mText, lDontAutoDelete, bIsGroup, lParentID, QuickPasteText, stickyPosition, stickyClipOrder, stickyClipGroupOrder, lastPasteDate)
             VALUES (104, 1731000400, 'text-float-sticky', 0, 0, -1, 'txt-pin', 0.0, '3.5', 0.0, 0)",
            [],
        )?;

        // 5) Negative REAL sentinels in both sticky columns -> must not be favorite.
        conn.execute(
            "INSERT INTO Main (lID, lDate, mText, lDontAutoDelete, bIsGroup, lParentID, QuickPasteText, stickyPosition, stickyClipOrder, stickyClipGroupOrder, lastPasteDate)
             VALUES (105, 1731000500, 'normal-unpinned-negative', 0, 0, 2, 'not-fav', -1.0, -2147483647.0, -0.5, 0)",
            [],
        )?;

        // 6) Zero sticky floats -> must not be favorite.
        conn.execute(
            "INSERT INTO Main (lID, lDate, mText, lDontAutoDelete, bIsGroup, lParentID, QuickPasteText, stickyPosition, stickyClipOrder, stickyClipGroupOrder, lastPasteDate)
             VALUES (106, 1731000600, 'normal-unpinned-zero', 0, 0, -1, '', 0.0, 0.0, 0.0, 0)",
            [],
        )?;
    }

    let store = open_fresh_history_store(tmp.path())?;
    let stats = import_ditto_database(&store, &ditto_path)?;
    assert_eq!(stats.groups_created, 2);
    assert_eq!(stats.imported_items, 6);
    assert_eq!(stats.skipped_duplicates, 0);

    let svc = ClipboardService::new(store);
    let groups = svc.list_groups()?;
    let ops_group_id = groups
        .iter()
        .find(|g| g.name == "Ops Commands")
        .map(|g| g.id)
        .ok_or("expected Ops Commands group to exist")?;
    let scratch_group_id = groups
        .iter()
        .find(|g| g.name == "Scratch")
        .map(|g| g.id)
        .ok_or("expected Scratch group to exist")?;

    let favorites = svc.query_summaries(FilterTab::Favorites, None, "", false, 20)?;
    let fav_previews: BTreeSet<String> =
        favorites.iter().map(|it| it.preview_text.clone()).collect();
    assert_eq!(
        fav_previews,
        BTreeSet::from([
            "fractional-sticky-order".to_owned(),
            "kubectl get pods -A".to_owned(),
            "dont-auto-delete-item".to_owned(),
            "text-float-sticky".to_owned(),
        ]),
        "only positive REAL sticky orders or lDontAutoDelete clips should become favorites"
    );

    let group_pinned = favorites
        .iter()
        .find(|it| it.preview_text == "kubectl get pods -A")
        .ok_or("expected group-pinned clip in favorites")?;
    assert_eq!(group_pinned.group_id, Some(ops_group_id));
    assert_eq!(group_pinned.alias, "k8s-pods");

    let unpinned_all = svc.query_summaries(FilterTab::All, None, "", true, 20)?;
    let unpinned_previews: BTreeSet<String> = unpinned_all
        .iter()
        .map(|it| it.preview_text.clone())
        .collect();
    assert_eq!(
        unpinned_previews,
        BTreeSet::from([
            "normal-unpinned-negative".to_owned(),
            "normal-unpinned-zero".to_owned(),
        ])
    );

    let scratch_items =
        svc.query_summaries(FilterTab::All, Some(scratch_group_id), "", false, 20)?;
    assert_eq!(scratch_items.len(), 1);
    assert_eq!(scratch_items[0].preview_text, "normal-unpinned-negative");
    assert!(!scratch_items[0].is_pinned);
    Ok(())
}

#[test]
fn regression_mixed_payloads_text_richtext_png_cf_dib_and_readonly_source() -> TestResult {
    let tmp = TempDirGuard::new("mixed_payloads")?;
    let ditto_path = tmp.path().join("Ditto.db");
    let expected_png = make_png(8, 6, [59, 130, 246, 255])?;
    let expected_dib = make_cf_dib(5, 7, [34, 197, 94, 255]);

    {
        let conn = Connection::open(&ditto_path)?;
        init_ditto_schema(&conn)?;

        // Clip 1: Unicode text overriding mText.
        conn.execute(
            "INSERT INTO Main (lID, lDate, mText, lDontAutoDelete, bIsGroup, lParentID, QuickPasteText, stickyPosition, stickyClipOrder, stickyClipGroupOrder, lastPasteDate)
             VALUES (201, 1732000100, 'truncated', 0, 0, -1, 'plain-note', 0.0, 0.0, 0.0, 0)",
            [],
        )?;
        conn.execute(
            "INSERT INTO Data (lParentID, strClipBoardFormat, ooData) VALUES (?1, ?2, ?3)",
            params![
                201i64,
                "CF_UNICODETEXT",
                encode_utf16le_nul("Full Unicode Text Payload 你好")
            ],
        )?;

        // Clip 2: RichText (Unicode + HTML + RTF).
        conn.execute(
            "INSERT INTO Main (lID, lDate, mText, lDontAutoDelete, bIsGroup, lParentID, QuickPasteText, stickyPosition, stickyClipOrder, stickyClipGroupOrder, lastPasteDate)
             VALUES (202, 1732000200, 'rich fallback', 0, 0, -1, 'rich-note', 0.0, 0.0, 0.0, 0)",
            [],
        )?;
        conn.execute(
            "INSERT INTO Data (lParentID, strClipBoardFormat, ooData) VALUES (?1, ?2, ?3)",
            params![202i64, "CF_UNICODETEXT", encode_utf16le_nul("Rich Body")],
        )?;
        conn.execute(
            "INSERT INTO Data (lParentID, strClipBoardFormat, ooData) VALUES (?1, ?2, ?3)",
            params![202i64, "HTML Format", "<p><strong>Rich Body</strong></p>"],
        )?;
        conn.execute(
            "INSERT INTO Data (lParentID, strClipBoardFormat, ooData) VALUES (?1, ?2, ?3)",
            params![202i64, "Rich Text Format", r"{\rtf1\ansi Rich Body}"],
        )?;

        // Clip 3: Native PNG image.
        conn.execute(
            "INSERT INTO Main (lID, lDate, mText, lDontAutoDelete, bIsGroup, lParentID, QuickPasteText, stickyPosition, stickyClipOrder, stickyClipGroupOrder, lastPasteDate)
             VALUES (203, 1732000300, '', 0, 0, -1, 'png-img', 0.0, -2147483647.0, 0.0, 0)",
            [],
        )?;
        conn.execute(
            "INSERT INTO Data (lParentID, strClipBoardFormat, ooData) VALUES (?1, ?2, ?3)",
            params![203i64, "PNG", expected_png.as_slice()],
        )?;

        // Clip 4: Raw Win32 CF_DIB image (converted to PNG on import).
        conn.execute(
            "INSERT INTO Main (lID, lDate, mText, lDontAutoDelete, bIsGroup, lParentID, QuickPasteText, stickyPosition, stickyClipOrder, stickyClipGroupOrder, lastPasteDate)
             VALUES (204, 1732000400, '', 0, 0, -1, 'dib-img', 0.0, -2147483647.0, 0.0, 0)",
            [],
        )?;
        conn.execute(
            "INSERT INTO Data (lParentID, strClipBoardFormat, ooData) VALUES (?1, ?2, ?3)",
            params![204i64, "CF_DIB", expected_dib.as_slice()],
        )?;
    }

    let source_hash_before = sha256_hex(&fs::read(&ditto_path)?);
    let store = open_fresh_history_store(tmp.path())?;
    let stats = import_ditto_database(&store, &ditto_path)?;
    let source_hash_after = sha256_hex(&fs::read(&ditto_path)?);

    assert_eq!(
        source_hash_before, source_hash_after,
        "Ditto.db must be opened strictly read-only without mutating source bytes"
    );
    assert_eq!(stats.imported_items, 4);
    assert_eq!(stats.skipped_unsupported, 0);

    let svc = ClipboardService::new(store);
    let all = svc.query_summaries(FilterTab::All, None, "", false, 20)?;
    assert_eq!(all.len(), 4);

    let plain_summary = all
        .iter()
        .find(|s| s.alias == "plain-note")
        .ok_or("missing imported plain text clip")?;
    assert_eq!(plain_summary.kind, ClipKind::Text);
    assert_eq!(
        svc.load_payload_for_paste(plain_summary.id, false)?,
        ClipboardPayload::Text {
            plain: "Full Unicode Text Payload 你好".to_owned(),
        }
    );

    let rich_summary = all
        .iter()
        .find(|s| s.alias == "rich-note")
        .ok_or("missing imported rich text clip")?;
    assert_eq!(rich_summary.kind, ClipKind::RichText);
    match svc.load_payload_for_paste(rich_summary.id, false)? {
        ClipboardPayload::RichText { plain, html, rtf } => {
            assert_eq!(plain, "Rich Body");
            assert_eq!(html.as_deref(), Some("<p><strong>Rich Body</strong></p>"));
            assert_eq!(rtf.as_deref(), Some(r"{\rtf1\ansi Rich Body}"));
        }
        other => {
            assert!(
                matches!(other, ClipboardPayload::RichText { .. }),
                "expected RichText payload, got {other:?}"
            );
        }
    }

    let png_summary = all
        .iter()
        .find(|s| s.alias == "png-img")
        .ok_or("missing imported PNG clip")?;
    assert_eq!(png_summary.kind, ClipKind::Image);
    match svc.load_payload_for_paste(png_summary.id, false)? {
        ClipboardPayload::Image {
            png_bytes,
            width,
            height,
        } => {
            assert_eq!((width, height), (8, 6));
            assert_eq!(png_bytes, expected_png);
        }
        other => {
            assert!(
                matches!(other, ClipboardPayload::Image { .. }),
                "expected PNG Image payload, got {other:?}"
            );
        }
    }

    let dib_summary = all
        .iter()
        .find(|s| s.alias == "dib-img")
        .ok_or("missing imported CF_DIB clip")?;
    assert_eq!(dib_summary.kind, ClipKind::Image);
    match svc.load_payload_for_paste(dib_summary.id, false)? {
        ClipboardPayload::Image {
            png_bytes,
            width,
            height,
        } => {
            assert_eq!((width, height), (5, 7));
            assert!(
                png_bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
                "CF_DIB payload must be re-encoded as valid PNG"
            );
        }
        other => {
            assert!(
                matches!(other, ClipboardPayload::Image { .. }),
                "expected converted CF_DIB Image payload, got {other:?}"
            );
        }
    }

    Ok(())
}

#[test]
fn regression_idempotent_reimport_and_sha256_content_dedup() -> TestResult {
    let tmp = TempDirGuard::new("idempotent_dedup")?;
    let ditto_path = tmp.path().join("Ditto.db");
    let png = make_png(4, 4, [239, 68, 68, 255])?;

    {
        let conn = Connection::open(&ditto_path)?;
        init_ditto_schema(&conn)?;

        conn.execute(
            "INSERT INTO Main (lID, lDate, mText, lDontAutoDelete, bIsGroup, lParentID, QuickPasteText, stickyPosition, stickyClipOrder, stickyClipGroupOrder, lastPasteDate)
             VALUES (10, 1733000000, 'Dev Snippets', 0, 1, -1, '', 0.0, 0.0, 0.0, 0)",
            [],
        )?;
        conn.execute(
            "INSERT INTO Main (lID, lDate, mText, lDontAutoDelete, bIsGroup, lParentID, QuickPasteText, stickyPosition, stickyClipOrder, stickyClipGroupOrder, lastPasteDate)
             VALUES (301, 1733000100, 'cargo test --workspace', 0, 0, 10, 'run-tests', 0.0, 1.0, 0.0, 0)",
            [],
        )?;
        conn.execute(
            "INSERT INTO Main (lID, lDate, mText, lDontAutoDelete, bIsGroup, lParentID, QuickPasteText, stickyPosition, stickyClipOrder, stickyClipGroupOrder, lastPasteDate)
             VALUES (302, 1733000200, '', 0, 0, -1, 'red-dot', 0.0, 0.0, 0.0, 0)",
            [],
        )?;
        conn.execute(
            "INSERT INTO Data (lParentID, strClipBoardFormat, ooData) VALUES (?1, ?2, ?3)",
            params![302i64, "PNG", png.as_slice()],
        )?;
    }

    let store = open_fresh_history_store(tmp.path())?;

    // First import: 1 group + 2 items.
    let first = import_ditto_database(&store, &ditto_path)?;
    assert_eq!(first.groups_created, 1);
    assert_eq!(first.imported_items, 2);
    assert_eq!(first.skipped_duplicates, 0);

    // Second import of identical DB: idempotent.
    let second = import_ditto_database(&store, &ditto_path)?;
    assert_eq!(second.groups_created, 0);
    assert_eq!(second.imported_items, 0);
    assert_eq!(second.skipped_duplicates, 2);

    // Append duplicate content under brand-new lIDs + case-variant group + 1 genuinely new clip.
    {
        let conn = Connection::open(&ditto_path)?;
        conn.execute(
            "INSERT INTO Main (lID, lDate, mText, lDontAutoDelete, bIsGroup, lParentID, QuickPasteText, stickyPosition, stickyClipOrder, stickyClipGroupOrder, lastPasteDate)
             VALUES (11, 1733000250, 'dev snippets', 0, 1, -1, '', 0.0, 0.0, 0.0, 0)",
            [],
        )?;
        // Same text content as lID=301 -> must be deduplicated by SHA-256.
        conn.execute(
            "INSERT INTO Main (lID, lDate, mText, lDontAutoDelete, bIsGroup, lParentID, QuickPasteText, stickyPosition, stickyClipOrder, stickyClipGroupOrder, lastPasteDate)
             VALUES (303, 1733000300, 'cargo test --workspace', 0, 0, 11, '', 0.0, 0.0, 0.0, 0)",
            [],
        )?;
        // Same PNG bytes as lID=302 -> must be deduplicated by SHA-256.
        conn.execute(
            "INSERT INTO Main (lID, lDate, mText, lDontAutoDelete, bIsGroup, lParentID, QuickPasteText, stickyPosition, stickyClipOrder, stickyClipGroupOrder, lastPasteDate)
             VALUES (304, 1733000400, '', 0, 0, -1, '', 0.0, 0.0, 0.0, 0)",
            [],
        )?;
        conn.execute(
            "INSERT INTO Data (lParentID, strClipBoardFormat, ooData) VALUES (?1, ?2, ?3)",
            params![304i64, "PNG", png.as_slice()],
        )?;
        // Brand-new unique text clip -> must be imported once.
        conn.execute(
            "INSERT INTO Main (lID, lDate, mText, lDontAutoDelete, bIsGroup, lParentID, QuickPasteText, stickyPosition, stickyClipOrder, stickyClipGroupOrder, lastPasteDate)
             VALUES (305, 1733000500, 'cargo clippy --workspace --all-targets -- -D warnings', 0, 0, 11, 'lint', 0.0, 0.0, 0.0, 0)",
            [],
        )?;
    }

    let third = import_ditto_database(&store, &ditto_path)?;
    assert_eq!(third.groups_created, 0);
    assert_eq!(third.imported_items, 1);
    assert_eq!(third.skipped_duplicates, 4);

    let svc = ClipboardService::new(store);
    assert_eq!(svc.total_count()?, 3);
    assert_eq!(svc.list_groups()?.len(), 1);
    Ok(())
}

#[test]
fn regression_corrupted_truncated_missing_and_invalid_schema_db_return_err() -> TestResult {
    let tmp = TempDirGuard::new("corrupted_db")?;
    let store = open_fresh_history_store(tmp.path())?;

    // 1. Missing file path -> StorageError::NotFound.
    let missing_path = tmp.path().join("does_not_exist.db");
    let err_missing = import_ditto_database(&store, &missing_path);
    assert!(
        matches!(
            err_missing,
            Err(ClipboardXError::Storage(StorageError::NotFound(_)))
        ),
        "expected NotFound error for missing Ditto.db, got {err_missing:?}"
    );

    // 2. Garbage non-SQLite bytes -> clean Database error.
    let garbage_path = tmp.path().join("garbage.db");
    fs::write(
        &garbage_path,
        b"THIS IS NOT A SQLITE DATABASE FILE AT ALL!!!",
    )?;
    let err_garbage = import_ditto_database(&store, &garbage_path);
    assert!(
        matches!(
            err_garbage,
            Err(ClipboardXError::Storage(StorageError::Database(_)))
        ),
        "expected Database error for garbage file, got {err_garbage:?}"
    );

    // 3. Truncated or corrupted SQLite binary -> clean Database error.
    let truncated_path = tmp.path().join("truncated.db");
    {
        let conn = Connection::open(&truncated_path)?;
        init_ditto_schema(&conn)?;
        conn.execute(
            "INSERT INTO Main (lID, lDate, mText, bIsGroup) VALUES (1, 1733000000, 'abc', 0)",
            [],
        )?;
    }
    let mut raw = fs::read(&truncated_path)?;
    raw.truncate(128.min(raw.len()));
    fs::write(&truncated_path, &raw)?;
    let err_truncated = import_ditto_database(&store, &truncated_path);
    assert!(
        matches!(
            err_truncated,
            Err(ClipboardXError::Storage(StorageError::Database(_)))
        ),
        "expected Database error for truncated SQLite file, got {err_truncated:?}"
    );

    // 4. Valid SQLite database missing Ditto's Main/Data schema -> clean Database error.
    let wrong_schema_path = tmp.path().join("wrong_schema.db");
    {
        let conn = Connection::open(&wrong_schema_path)?;
        conn.execute_batch("CREATE TABLE unrelated (id INTEGER PRIMARY KEY, body TEXT);")?;
    }
    let err_wrong_schema = import_ditto_database(&store, &wrong_schema_path);
    match err_wrong_schema {
        Err(ClipboardXError::Storage(StorageError::Database(msg))) => {
            assert!(
                msg.contains("Main/Data"),
                "expected missing Main/Data diagnostic, got `{msg}`"
            );
        }
        other => {
            assert!(
                matches!(
                    other,
                    Err(ClipboardXError::Storage(StorageError::Database(_)))
                ),
                "expected Database error for non-Ditto SQLite DB, got {other:?}"
            );
        }
    }

    Ok(())
}
