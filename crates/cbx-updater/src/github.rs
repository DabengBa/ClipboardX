//! GitHub release discovery and manifest transport.

use std::time::Duration;

use cbx_domain::{UpdateChannel, UpdateClient, UpdateReleaseInfo, UpdaterError};
use serde::Deserialize;
use ureq::ResponseExt;

use crate::ManifestVerifier;
use crate::http::{format_http_error, send_get_with_fallback};
use crate::manifest::{
    DEFAULT_RELEASE_PUBLIC_KEY_HEX, RELEASE_MANIFEST_ASSET_NAME, is_newer_semver,
    platform_key_for_strategy,
};

const DEFAULT_GITHUB_RELEASES_URL: &str =
    "https://api.github.com/repos/GXSZone/ClipboardX/releases";
const DEFAULT_GITHUB_LATEST_WEB_URL: &str = "https://github.com/GXSZone/ClipboardX/releases/latest";
const DEFAULT_GITHUB_DOWNLOAD_BASE_URL: &str =
    "https://github.com/GXSZone/ClipboardX/releases/download";

#[derive(Debug, Deserialize)]
struct GitHubReleaseDto {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    #[serde(default)]
    assets: Vec<GitHubAssetDto>,
}

#[derive(Debug, Deserialize)]
struct GitHubAssetDto {
    name: String,
    browser_download_url: String,
}

/// Zero-telemetry GitHub Releases updater checking Ed25519-signed `clipboardx-manifest.json`.
#[derive(Debug, Clone)]
pub struct GitHubUpdateClient {
    current_version: String,
    platform_key: String,
    public_key_hex: String,
    releases_api_url: String,
}

impl GitHubUpdateClient {
    pub fn new(current_version: impl Into<String>) -> Self {
        let strategy = crate::lifecycle::detect_self_update_strategy();
        Self {
            current_version: current_version.into(),
            platform_key: platform_key_for_strategy(strategy).to_owned(),
            public_key_hex: DEFAULT_RELEASE_PUBLIC_KEY_HEX.to_owned(),
            releases_api_url: DEFAULT_GITHUB_RELEASES_URL.to_owned(),
        }
    }

    pub fn with_public_key_hex(mut self, key_hex: impl Into<String>) -> Self {
        self.public_key_hex = key_hex.into();
        self
    }

    pub fn with_releases_api_url(mut self, url: impl Into<String>) -> Self {
        self.releases_api_url = url.into();
        self
    }

    pub fn with_platform_key(mut self, platform_key: impl Into<String>) -> Self {
        self.platform_key = platform_key.into();
        self
    }

    pub fn public_key_hex(&self) -> &str {
        &self.public_key_hex
    }

    pub fn platform_key(&self) -> &str {
        &self.platform_key
    }

    fn verifier(&self) -> ManifestVerifier<'_> {
        ManifestVerifier::new(
            &self.current_version,
            &self.platform_key,
            &self.public_key_hex,
        )
    }

    fn check_latest_via_api(
        &self,
        channel: UpdateChannel,
        user_agent: &str,
    ) -> Result<Option<UpdateReleaseInfo>, UpdaterError> {
        let timeout = Duration::from_secs(12);
        let api_url = if self.releases_api_url == DEFAULT_GITHUB_RELEASES_URL {
            format!("{DEFAULT_GITHUB_RELEASES_URL}?per_page=10")
        } else {
            self.releases_api_url.clone()
        };

        let releases: Vec<GitHubReleaseDto> = send_get_with_fallback(
            timeout,
            user_agent,
            &api_url,
            Some("application/vnd.github+json"),
        )?
        .body_mut()
        .read_json()
        .map_err(|err| UpdaterError::network(format_http_error(&err)))?;

        for rel in releases {
            if rel.draft {
                continue;
            }
            if channel == UpdateChannel::Stable && rel.prerelease {
                continue;
            }
            if !is_newer_semver(&self.current_version, &rel.tag_name) {
                continue;
            }
            let Some(manifest_asset) = rel
                .assets
                .iter()
                .find(|a| a.name == RELEASE_MANIFEST_ASSET_NAME)
            else {
                continue;
            };
            if !manifest_asset.browser_download_url.starts_with("https://") {
                continue;
            }
            let manifest_json = send_get_with_fallback(
                timeout,
                user_agent,
                &manifest_asset.browser_download_url,
                None,
            )?
            .body_mut()
            .read_to_string()
            .map_err(|err| UpdaterError::network(format_http_error(&err)))?;

            if let Some(verified) =
                self.verifier()
                    .evaluate_for_tag(&rel.tag_name, &manifest_json, channel)?
            {
                return Ok(Some(verified));
            }
        }

        Ok(None)
    }

    /// Fallback for unauthenticated API rate limits (HTTP 403/429) or blocked `api.github.com` paths:
    /// follows `github.com/.../releases/latest` redirect to discover the newest tag, then fetches and
    /// verifies `clipboardx-manifest.json` directly with Ed25519 + SHA-256.
    fn check_latest_via_web_redirect(
        &self,
        channel: UpdateChannel,
        user_agent: &str,
    ) -> Result<Option<UpdateReleaseInfo>, UpdaterError> {
        let timeout = Duration::from_secs(12);
        let resp = send_get_with_fallback(
            timeout,
            user_agent,
            DEFAULT_GITHUB_LATEST_WEB_URL,
            Some("text/html"),
        )?;
        let final_url = resp.get_uri().to_string();
        let Some(tag_name) = extract_release_tag_from_url(&final_url) else {
            return Ok(None);
        };
        if !is_newer_semver(&self.current_version, &tag_name) {
            return Ok(None);
        }

        let manifest_url =
            format!("{DEFAULT_GITHUB_DOWNLOAD_BASE_URL}/{tag_name}/{RELEASE_MANIFEST_ASSET_NAME}");
        let mut manifest_resp =
            match send_get_with_fallback(timeout, user_agent, &manifest_url, None) {
                Ok(r) => r,
                Err(UpdaterError::Network(detail)) if detail.message() == "HTTP 404" => {
                    return Ok(None);
                }
                Err(err) => return Err(err),
            };
        let manifest_json = manifest_resp
            .body_mut()
            .read_to_string()
            .map_err(|err| UpdaterError::network(format_http_error(&err)))?;

        self.verifier()
            .evaluate_for_tag(&tag_name, &manifest_json, channel)
    }
}

fn extract_release_tag_from_url(url: &str) -> Option<String> {
    let (_, tag) = url.trim().rsplit_once("/releases/tag/")?;
    let clean = tag.split(['?', '#']).next()?.trim().trim_end_matches('/');
    if clean.is_empty() {
        None
    } else {
        Some(clean.to_owned())
    }
}

impl UpdateClient for GitHubUpdateClient {
    fn check_latest(
        &self,
        channel: UpdateChannel,
    ) -> Result<Option<UpdateReleaseInfo>, UpdaterError> {
        if !self.releases_api_url.starts_with("https://") {
            return Err(UpdaterError::network(
                "update endpoint must use HTTPS".to_owned(),
            ));
        }

        let user_agent = format!("ClipboardX/{}", self.current_version);
        match self.check_latest_via_api(channel, &user_agent) {
            Ok(res) => Ok(res),
            Err(api_err @ UpdaterError::Network(_))
                if self.releases_api_url == DEFAULT_GITHUB_RELEASES_URL =>
            {
                tracing::warn!(error = %api_err, "GitHub API update check failed; trying web redirect fallback");
                match self.check_latest_via_web_redirect(channel, &user_agent) {
                    Ok(res) => Ok(res),
                    Err(web_err) => {
                        tracing::warn!(error = %web_err, "GitHub web update fallback failed");
                        Err(api_err)
                    }
                }
            }
            Err(err) => Err(err),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_release_tag_from_redirect_url() {
        assert_eq!(
            extract_release_tag_from_url(
                "https://github.com/GXSZone/ClipboardX/releases/tag/v0.2.0"
            ),
            Some("v0.2.0".to_owned())
        );
        assert_eq!(
            extract_release_tag_from_url(
                "https://github.com/GXSZone/ClipboardX/releases/tag/v0.2.0/?foo=1"
            ),
            Some("v0.2.0".to_owned())
        );
        assert_eq!(
            extract_release_tag_from_url("https://github.com/GXSZone/ClipboardX/releases"),
            None
        );
    }

    #[test]
    fn release_discovery_ignores_unsigned_notes() {
        // Release DTO deserialization deliberately ignores unsigned `body` payloads.
        let dto: Result<GitHubReleaseDto, _> = serde_json::from_str(
            r#"{
                "tag_name": "v0.8.18",
                "draft": false,
                "prerelease": false,
                "html_url": "https://github.com/GXSZone/ClipboardX/releases/tag/v0.8.18",
                "body": "UNTRUSTED PHISHING BODY",
                "assets": []
            }"#,
        );
        let GitHubReleaseDto {
            tag_name,
            draft,
            prerelease,
            assets,
        } = dto.expect("valid release metadata");
        assert_eq!(tag_name, "v0.8.18");
        assert!(!draft && !prerelease && assets.is_empty());
    }
}
