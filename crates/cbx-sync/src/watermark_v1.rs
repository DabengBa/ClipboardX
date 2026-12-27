//! Migration from history databases with a single unscoped replay request.

use cbx_domain::StorageError;
use cbx_storage::SyncOplogRepo;

use super::{GROUP_CLOCK_REPLAY_PENDING_KEY, watermark_key};

/// An old backfill marker is a request to replay, never proof that any remote was confirmed.
pub(super) fn group_replay_pending(
    oplog: &SyncOplogRepo<'_>,
    scope: &str,
) -> Result<bool, StorageError> {
    let scoped = watermark_key(scope, GROUP_CLOCK_REPLAY_PENDING_KEY);
    match oplog.find_sync_watermark(&scoped)? {
        Some(pending) => Ok(pending > 0),
        None => Ok(oplog.get_sync_watermark(GROUP_CLOCK_REPLAY_PENDING_KEY)? > 0),
    }
}
