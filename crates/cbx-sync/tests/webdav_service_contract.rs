//! Opt-in smoke contract for an isolated real WebDAV service.

use std::env;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use cbx_storage::{BlobStore, HistoryStore};
use cbx_sync::{E2eeSyncCoordinator, SyncError, SyncTransport, WebDavTransport};
use zeroize::Zeroizing;

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
#[ignore = "requires a disposable loopback WebDAV sandbox"]
fn isolated_real_service_roundtrip() -> Result<(), Box<dyn std::error::Error>> {
    let service = env::var("CBX_DAV_TEST_SERVICE")?;
    if !matches!(
        service.as_str(),
        "apache" | "nginx" | "rclone" | "nextcloud"
    ) {
        return Err("unknown WebDAV sandbox service label".into());
    }
    let endpoint = env::var("CBX_DAV_TEST_ENDPOINT")?;
    let uri: ureq::http::Uri = endpoint.parse().map_err(|_| "invalid sandbox endpoint")?;
    if !matches!(uri.host(), Some("127.0.0.1" | "[::1]")) || uri.port_u16().is_none() {
        return Err("sandbox requires explicit loopback address and port".into());
    }
    let collection = env::var("CBX_DAV_TEST_COLLECTION")?;
    if collection.trim_matches('/').is_empty() {
        return Err("sandbox requires a dedicated disposable collection".into());
    }
    let username = env::var("CBX_DAV_TEST_USERNAME")?;
    let transport = WebDavTransport::new(
        &endpoint,
        &username,
        Zeroizing::new(env::var("CBX_DAV_TEST_PASSWORD")?),
        &collection,
    )?;
    let rejected = WebDavTransport::new(
        endpoint,
        username,
        Zeroizing::new(format!(
            "invalid-sandbox-password-{:016x}",
            rand::random::<u64>()
        )),
        collection,
    )?;
    assert!(matches!(
        rejected.exists("repo_meta.json"),
        Err(SyncError::Unauthorized(_))
    ));
    transport.test_connection()?;
    transport.ensure_dir("nodes")?;
    assert!(
        transport.list_dir_files("nodes")?.is_empty(),
        "collection must start empty"
    );

    let scratch = env::temp_dir().join(format!("cbx-dav-{:016x}", rand::random::<u64>()));
    fs::create_dir(&scratch)?;
    let scratch = TempDir(scratch);
    let a = HistoryStore::open(
        &scratch.0.join("a.db"),
        Arc::new(BlobStore::new(scratch.0.join("a"))?),
    )?;
    let b = HistoryStore::open(
        &scratch.0.join("b.db"),
        Arc::new(BlobStore::new(scratch.0.join("b"))?),
    )?;
    let canary = "sandbox-private-group-canary";
    let passphrase = b"local disposable WebDAV sandbox passphrase";
    a.taxonomy().create_group(canary, 1_700_000_000_000)?;
    let upload = E2eeSyncCoordinator::sync_once(&a, &transport, passphrase, 1_700_000_000_000)?;
    assert!(upload.is_complete() && upload.pushed_events > 0);
    let node = a.sync_oplog().local_sync_node_id()?;
    assert_eq!(
        transport.list_dir_files("nodes")?,
        vec![format!("{node}.cxs")]
    );
    let sealed = transport
        .get_optional(&format!("nodes/{node}.cxs"))?
        .ok_or("missing node index")?;
    assert!(
        !sealed
            .windows(canary.len())
            .any(|window| window == canary.as_bytes())
    );

    let download = E2eeSyncCoordinator::sync_once(&b, &transport, passphrase, 1_700_000_000_001)?;
    assert!(download.is_complete() && download.pulled_events > 0);
    assert_eq!(
        b.taxonomy()
            .list_groups()?
            .iter()
            .filter(|g| g.name == canary)
            .count(),
        1
    );
    let repeat = E2eeSyncCoordinator::sync_once(&b, &transport, passphrase, 1_700_000_000_002)?;
    assert!(repeat.is_complete());
    assert_eq!((repeat.pushed_events, repeat.pulled_events), (0, 0));
    println!("service={service} checks=auth,empty,discovery,push,pull,idempotency outcome=passed");
    Ok(())
}
