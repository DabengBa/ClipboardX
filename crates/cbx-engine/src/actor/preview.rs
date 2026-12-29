//! Off-thread source reads for time-delayed image previews.
use super::{ClipItemId, ClipboardXError, CoreEngineActor};
impl CoreEngineActor {
    pub fn load_preview_source(
        &self,
        id: ClipItemId,
        content_hash: String,
    ) -> Result<Option<Vec<u8>>, ClipboardXError> {
        self.exec_query(content_hash.len().saturating_add(128), move |e| {
            let item = e.load_cold_clip(id)?;
            if item.summary.kind != cbx_domain::ClipKind::Image
                || item.summary.content_hash != content_hash
                || item.summary.byte_size > 20 * 1024 * 1024
            {
                return Ok(None);
            }
            let Some(hash) = item.primary_blob_ref() else {
                return Ok(None);
            };
            Ok(Some(e.store().blobs().get_bytes(hash)?))
        })
    }
}
