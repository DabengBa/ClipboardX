//! Conditional WebDAV registry writes and disposable capability probes.

use crate::error::SyncError;

use super::{SyncTransport, WebDavTransport};

/// Result of a conditional registry write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegistryWrite {
    Stored,
    Conflict,
    Unsupported,
}

/// A registry PUT may only create a missing resource or replace an exact strong version.
#[derive(Debug, Clone, Copy)]
pub enum RegistryCondition<'a> {
    Absent,
    Matches(&'a str),
}

pub(crate) fn strong_etag(tag: &str) -> bool {
    tag.strip_prefix('"')
        .and_then(|tag| tag.strip_suffix('"'))
        .is_some_and(|tag| {
            tag.bytes()
                .all(|byte| byte == 0x21 || (0x23..=0x7e).contains(&byte))
        })
}

impl WebDavTransport {
    fn put_with_precondition(
        &self,
        url: &str,
        bytes: &[u8],
        condition: RegistryCondition<'_>,
    ) -> Result<RegistryWrite, SyncError> {
        let header = match condition {
            RegistryCondition::Absent => ("If-None-Match", "*"),
            RegistryCondition::Matches(tag) if strong_etag(tag) => ("If-Match", tag),
            RegistryCondition::Matches(_) => return Ok(RegistryWrite::Unsupported),
        };
        let response = self.execute_webdav_request(
            "registry PUT",
            "PUT",
            url,
            &[("Content-Type", "application/octet-stream"), header],
            bytes,
        )?;
        match response.status().as_u16() {
            200 | 201 | 204 => Ok(RegistryWrite::Stored),
            412 => Ok(RegistryWrite::Conflict),
            400 | 405 | 409 | 428 | 501 => Ok(RegistryWrite::Unsupported),
            202 | 207 | 500 | 502 | 504 if !response.headers().contains_key("Retry-After") => {
                Err(SyncError::RemoteWriteUnknown)
            }
            status => Err(Self::map_webdav_error_status(
                "registry PUT",
                status,
                response.headers(),
            )),
        }
    }

    fn registry_preconditions_work(&self) -> Result<bool, SyncError> {
        let mut tested = self
            .registry_preconditions
            .lock()
            .map_err(|_| SyncError::Transport("registry capability lock poisoned".into()))?;
        if let Some(result) = *tested {
            return Ok(result);
        }
        let nonce = rand::random::<u64>();
        let probe = format!(".clipboardx-precondition-{nonce:016x}");
        let url = self.build_url(&self.combined_rel_segments(&probe)?, false);
        let initial = nonce.to_le_bytes();
        let alternate = (!nonce).to_le_bytes();
        let stale = format!("\"probe-{nonce:016x}\"");
        let result = (|| {
            if !self.put_bytes_direct(&probe, &initial)? {
                return Ok(false);
            }
            for condition in [
                RegistryCondition::Absent,
                RegistryCondition::Matches(&stale),
            ] {
                if self.put_with_precondition(&url, &alternate, condition)?
                    != RegistryWrite::Conflict
                {
                    return Ok(false);
                }
            }
            Ok(true)
        })();
        let cleanup = self.delete_registry_probe(&url);
        if let Err(error) = cleanup {
            // Probe data is random and is isolated from registry and business objects.
            tracing::warn!(%error, "WebDAV registry probe cleanup could not be confirmed");
            *tested = Some(false);
            return result.map(|_| false);
        }
        if let Ok(result) = result {
            *tested = Some(result);
        }
        result
    }

    fn delete_registry_probe(&self, url: &str) -> Result<(), SyncError> {
        let response =
            self.execute_webdav_request("registry probe cleanup", "DELETE", url, &[], &[])?;
        match response.status().as_u16() {
            200 | 204 | 404 => Ok(()),
            status => Err(Self::map_webdav_error_status(
                "registry probe cleanup",
                status,
                response.headers(),
            )),
        }
    }

    pub(super) fn put_registry_object(
        &self,
        rel_path: &str,
        bytes: &[u8],
        condition: RegistryCondition<'_>,
    ) -> Result<RegistryWrite, SyncError> {
        if !self.registry_preconditions_work()? {
            return Ok(RegistryWrite::Unsupported);
        }
        let url = self.build_url(&self.combined_rel_segments(rel_path)?, false);
        self.put_with_precondition(&url, bytes, condition)
    }
}
