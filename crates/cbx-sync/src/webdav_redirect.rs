//! Controlled HTTPS-only, credential-stripped, SSRF-guarded redirect handling and agent policy
//! for WebDAV `GET` downloads (supporting object-storage/CDN-backed providers such as 123pan).

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::time::Duration;

use ureq::config::Config;
use ureq::http::Uri;
use ureq::tls::{RootCerts, TlsConfig};
use ureq::unversioned::resolver::{DefaultResolver, ResolvedSocketAddrs, Resolver};
use ureq::unversioned::transport::DefaultConnector;
use ureq::{Agent, Proxy};

use crate::error::SyncError;

pub(crate) const WEBDAV_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub(crate) const WEBDAV_GLOBAL_TIMEOUT: Duration = Duration::from_secs(30);
pub(crate) const WEBDAV_USER_AGENT: &str = "ClipboardX-Sync/1.0";

pub(crate) fn remaining_download_time(elapsed: Duration) -> Result<Duration, SyncError> {
    WEBDAV_GLOBAL_TIMEOUT
        .checked_sub(elapsed)
        .filter(|d| !d.is_zero())
        .ok_or(SyncError::RemoteTimeout)
}

/// Maximum number of controlled `GET` redirects followed for a single WebDAV download.
pub(crate) const MAX_WEBDAV_GET_REDIRECTS: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WebDavAgentPolicy {
    pub(crate) use_env_proxy: bool,
    pub(crate) https_only: bool,
    pub(crate) max_redirects: u32,
}

pub(crate) fn resolve_webdav_agent_policy(lower_url: &str) -> WebDavAgentPolicy {
    WebDavAgentPolicy {
        use_env_proxy: !is_loopback_endpoint(lower_url),
        https_only: lower_url.starts_with("https://"),
        max_redirects: 0,
    }
}

pub(crate) fn build_webdav_agent(policy: WebDavAgentPolicy) -> Agent {
    let tls_config = TlsConfig::builder()
        .root_certs(RootCerts::PlatformVerifier)
        .build();
    let proxy = if policy.use_env_proxy {
        Proxy::try_from_env()
    } else {
        None
    };

    Agent::config_builder()
        .https_only(policy.https_only)
        .max_redirects(policy.max_redirects)
        .http_status_as_error(false)
        .allow_non_standard_methods(true)
        .timeout_connect(Some(WEBDAV_CONNECT_TIMEOUT))
        .timeout_global(Some(WEBDAV_GLOBAL_TIMEOUT))
        .user_agent(WEBDAV_USER_AGENT)
        .tls_config(tls_config)
        .proxy(proxy)
        .build()
        .into()
}

/// Builds the dedicated HTTPS-only, zero-auto-redirect agent used exclusively for cross-origin
/// WebDAV `GET` redirect hops, backed by [`PublicOnlyRedirectResolver`] to block DNS rebinding
/// into loopback, private, link-local, or reserved networks.
pub(crate) fn build_webdav_redirect_agent() -> Agent {
    let tls_config = TlsConfig::builder()
        .root_certs(RootCerts::PlatformVerifier)
        .build();
    let config = Agent::config_builder()
        .https_only(true)
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_connect(Some(WEBDAV_CONNECT_TIMEOUT))
        .timeout_global(Some(WEBDAV_GLOBAL_TIMEOUT))
        .user_agent(WEBDAV_USER_AGENT)
        .tls_config(tls_config)
        .proxy(Proxy::try_from_env())
        .build();
    Agent::with_parts(
        config,
        DefaultConnector::default(),
        PublicOnlyRedirectResolver,
    )
}

#[derive(Debug, Default)]
struct PublicOnlyRedirectResolver;

impl Resolver for PublicOnlyRedirectResolver {
    fn resolve(
        &self,
        uri: &Uri,
        config: &Config,
        timeout: ureq::unversioned::transport::NextTimeout,
    ) -> Result<ResolvedSocketAddrs, ureq::Error> {
        // Allow resolving the explicitly configured proxy server itself (e.g. a local loopback
        // HTTP/SOCKS proxy); target hosts still pass URL host/IP validation before dialing.
        if config.proxy().is_some_and(|proxy| proxy.uri() == uri) {
            return DefaultResolver::default().resolve(uri, config, timeout);
        }
        let host = uri.host().unwrap_or("");
        if is_non_public_redirect_host(host) {
            return Err(ureq::Error::Io(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "redirect target host blocked by SSRF policy",
            )));
        }
        let resolved = DefaultResolver::default().resolve(uri, config, timeout)?;
        let ips: Vec<IpAddr> = resolved.iter().map(|addr| addr.ip()).collect();
        if validate_resolved_redirect_ips(&ips).is_err() {
            return Err(ureq::Error::Io(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "redirect target resolved to non-public address",
            )));
        }
        Ok(resolved)
    }
}

/// Normalized HTTP(S) origin tuple `(scheme, lower_host, effective_port)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WebDavOrigin {
    pub(crate) scheme: String,
    pub(crate) host: String,
    pub(crate) port: u16,
}

impl WebDavOrigin {
    pub(crate) fn parse(url: &str) -> Result<Self, SyncError> {
        let parsed = parse_http_url_parts(url)?;
        Ok(parsed.origin)
    }
}

/// Validated next hop produced by [`validate_redirect_hop`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RedirectStep {
    pub(crate) next_url: String,
    pub(crate) same_origin: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedHttpUrl {
    origin: WebDavOrigin,
    authority: String,
    path: String,
    query: Option<String>,
}

impl ParsedHttpUrl {
    fn to_url_string(&self) -> String {
        let mut out = format!("{}://{}{}", self.origin.scheme, self.authority, self.path);
        if let Some(q) = &self.query {
            out.push('?');
            out.push_str(q);
        }
        out
    }
}

pub(crate) fn is_redirect_status(status: u16) -> bool {
    matches!(status, 301 | 302 | 303 | 307 | 308)
}

/// Resolves and validates a `Location` header for a WebDAV `GET` redirect hop.
///
/// Security invariants:
/// - Rejects missing, blank, control-character, non-HTTP(S), or userinfo-bearing targets.
/// - Rejects HTTPS -> HTTP downgrades unconditionally when `initial_https_only` is set.
/// - For cross-origin targets, requires `https://` unconditionally and rejects loopback,
///   private, link-local, CGNAT, multicast, reserved, or local-suffix hosts/IPs.
pub(crate) fn validate_redirect_hop(
    initial_origin: &WebDavOrigin,
    current_url: &str,
    raw_location: &str,
    initial_https_only: bool,
) -> Result<RedirectStep, SyncError> {
    let resolved = resolve_redirect_url(current_url, raw_location)?;
    let same_origin = resolved.origin == *initial_origin;

    if initial_https_only && resolved.origin.scheme != "https" {
        return Err(SyncError::Transport(
            "WebDAV GET redirect downgraded from https:// to plaintext http://".to_owned(),
        ));
    }

    if !same_origin {
        if resolved.origin.scheme != "https" {
            return Err(SyncError::Transport(
                "WebDAV GET cross-origin redirect must use https://".to_owned(),
            ));
        }
        if is_non_public_redirect_host(&resolved.origin.host) {
            return Err(SyncError::Transport(
                "WebDAV GET redirect target blocked by SSRF policy".to_owned(),
            ));
        }
    }

    let next_url = resolved.to_url_string();
    Uri::try_from(next_url.as_str()).map_err(|_| {
        SyncError::Transport("WebDAV GET redirect produced an invalid URI".to_owned())
    })?;

    Ok(RedirectStep {
        next_url,
        same_origin,
    })
}

/// Verifies that every resolved IP address for a cross-origin redirect target is globally routable.
pub(crate) fn validate_resolved_redirect_ips(ips: &[IpAddr]) -> Result<(), SyncError> {
    if ips.is_empty() || !ips.iter().copied().all(is_globally_routable_ip) {
        return Err(SyncError::Transport(
            "WebDAV GET redirect resolved to non-public address".to_owned(),
        ));
    }
    Ok(())
}

/// Returns `true` when `ip` is a globally routable public IPv4/IPv6 address suitable for a
/// cross-origin redirect target (rejecting loopback, private, link-local, CGNAT, documentation,
/// benchmarking, multicast, broadcast, unspecified, reserved, and non-public IPv4-mapped IPv6).
pub(crate) fn is_globally_routable_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_globally_routable_ipv4(v4),
        IpAddr::V6(v6) => is_globally_routable_ipv6(v6),
    }
}

fn is_globally_routable_ipv4(v4: Ipv4Addr) -> bool {
    let oct = v4.octets();
    let is_this_network = oct[0] == 0;
    let is_cgnat = oct[0] == 100 && (64..=127).contains(&oct[1]);
    let is_ietf_protocol = oct[0] == 192 && oct[1] == 0 && oct[2] == 0;
    let is_benchmarking = oct[0] == 198 && (18..=19).contains(&oct[1]);
    let is_reserved = oct[0] >= 240;

    !(v4.is_unspecified()
        || is_this_network
        || v4.is_loopback()
        || v4.is_private()
        || v4.is_link_local()
        || is_cgnat
        || v4.is_multicast()
        || v4.is_broadcast()
        || v4.is_documentation()
        || is_ietf_protocol
        || is_benchmarking
        || is_reserved)
}

fn is_globally_routable_ipv6(v6: Ipv6Addr) -> bool {
    if let Some(mapped_v4) = v6.to_ipv4_mapped() {
        return is_globally_routable_ipv4(mapped_v4);
    }
    let seg = v6.segments();
    // Reject IPv4-compatible deprecated prefix ::a.b.c.d (excluding :: and ::1 caught below).
    let is_ipv4_compatible = seg[0..6] == [0, 0, 0, 0, 0, 0] && (seg[6] != 0 || seg[7] > 1);
    let is_ula = (seg[0] & 0xfe00) == 0xfc00;
    let is_link_local = (seg[0] & 0xffc0) == 0xfe80;
    let is_site_local = (seg[0] & 0xffc0) == 0xfec0;
    let is_documentation = seg[0] == 0x2001 && seg[1] == 0x0db8;
    let is_discard = seg[0] == 0x0100 && seg[1] == 0 && seg[2] == 0 && seg[3] == 0;
    let is_nat64_well_known = seg[0] == 0x0064 && seg[1] == 0xff9b;
    let is_benchmarking = seg[0] == 0x2001 && seg[1] == 0x0002 && seg[2] == 0;
    let is_orchid = seg[0] == 0x2001 && (seg[1] & 0xfff0) == 0x0010;
    // Only global unicast (2000::/3) outside reserved sub-ranges is globally routable.
    let is_global_unicast_range = (seg[0] & 0xe000) == 0x2000;

    is_global_unicast_range
        && !(v6.is_unspecified()
            || v6.is_loopback()
            || v6.is_multicast()
            || is_ipv4_compatible
            || is_ula
            || is_link_local
            || is_site_local
            || is_documentation
            || is_discard
            || is_nat64_well_known
            || is_benchmarking
            || is_orchid)
}

pub(crate) fn is_non_public_redirect_host(raw_host: &str) -> bool {
    let trimmed = raw_host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.');
    if trimmed.is_empty() {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    if let Ok(ip) = lower.parse::<IpAddr>() {
        return !is_globally_routable_ip(ip);
    }
    // Reject non-standard numeric/octal/hex IPv4 shorthands (e.g. `2130706433`, `0x7f000001`).
    if is_numeric_ipv4_shorthand(&lower) {
        return true;
    }
    matches!(lower.as_str(), "localhost")
        || lower.ends_with(".localhost")
        || lower.ends_with(".local")
        || lower.ends_with(".lan")
        || lower.ends_with(".internal")
        || lower.ends_with(".home.arpa")
        || !lower.contains('.')
}

fn is_numeric_ipv4_shorthand(host: &str) -> bool {
    let mut parts = host.split('.');
    let mut count = 0usize;
    for part in &mut parts {
        count += 1;
        if part.is_empty() {
            return true;
        }
        let is_num = if let Some(hex) = part.strip_prefix("0x").or_else(|| part.strip_prefix("0X"))
        {
            !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit())
        } else {
            part.bytes().all(|b| b.is_ascii_digit())
        };
        if !is_num {
            return false;
        }
    }
    count > 0
}

fn resolve_redirect_url(current_url: &str, raw_location: &str) -> Result<ParsedHttpUrl, SyncError> {
    let trimmed = raw_location.trim();
    if trimmed.is_empty()
        || trimmed
            .bytes()
            .any(|b| b <= 0x20 || b == 0x7f || b == b'\\')
    {
        return Err(SyncError::Transport(
            "WebDAV GET redirect Location header is empty or contains invalid characters"
                .to_owned(),
        ));
    }
    let without_fragment = trimmed.split('#').next().unwrap_or("");
    if without_fragment.is_empty() {
        return Err(SyncError::Transport(
            "WebDAV GET redirect Location header has no target".to_owned(),
        ));
    }

    let current = parse_http_url_parts(current_url)?;
    if let Some(rest) = without_fragment.strip_prefix("//") {
        return parse_http_url_parts(&format!("{}:{}{rest}", current.origin.scheme, "//"));
    }
    if has_uri_scheme(without_fragment) {
        return parse_http_url_parts(without_fragment);
    }

    let (raw_path, query) = match without_fragment.split_once('?') {
        Some((p, q)) => (p, Some(q.to_owned())),
        None => (without_fragment, None),
    };
    let merged_path = if raw_path.is_empty() {
        current.path.clone()
    } else if raw_path.starts_with('/') {
        normalize_url_path(raw_path)
    } else {
        let base_dir = match current.path.rfind('/') {
            Some(idx) => &current.path[..=idx],
            None => "/",
        };
        normalize_url_path(&format!("{base_dir}{raw_path}"))
    };

    Ok(ParsedHttpUrl {
        origin: current.origin,
        authority: current.authority,
        path: merged_path,
        query,
    })
}

fn has_uri_scheme(value: &str) -> bool {
    let Some((scheme, _)) = value.split_once(':') else {
        return false;
    };
    let mut chars = scheme.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_alphabetic()
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

fn parse_http_url_parts(url: &str) -> Result<ParsedHttpUrl, SyncError> {
    let without_fragment = url.split('#').next().unwrap_or("");
    let Some((scheme_raw, after_scheme)) = without_fragment.split_once("://") else {
        return Err(SyncError::Transport(
            "WebDAV URL missing http:// or https:// scheme".to_owned(),
        ));
    };
    let scheme = scheme_raw.to_ascii_lowercase();
    let default_port = match scheme.as_str() {
        "http" => 80u16,
        "https" => 443u16,
        _ => {
            return Err(SyncError::Transport(
                "WebDAV redirect target uses unsupported URL scheme".to_owned(),
            ));
        }
    };

    let split_idx = after_scheme.find(['/', '?']).unwrap_or(after_scheme.len());
    let authority = &after_scheme[..split_idx];
    let tail = &after_scheme[split_idx..];

    if authority.is_empty() || authority.contains('@') {
        return Err(SyncError::Transport(
            "WebDAV redirect authority is empty or contains userinfo".to_owned(),
        ));
    }

    let (host, port) = parse_authority_host_port(authority, default_port)?;
    let (raw_path, query) = match tail.split_once('?') {
        Some((p, q)) => (p, Some(q.to_owned())),
        None => (tail, None),
    };
    let path = if raw_path.is_empty() {
        "/".to_owned()
    } else {
        normalize_url_path(raw_path)
    };

    Ok(ParsedHttpUrl {
        origin: WebDavOrigin { scheme, host, port },
        authority: authority.to_owned(),
        path,
        query,
    })
}

fn parse_authority_host_port(
    authority: &str,
    default_port: u16,
) -> Result<(String, u16), SyncError> {
    if let Some(rest) = authority.strip_prefix('[') {
        let Some((host_raw, after_bracket)) = rest.split_once(']') else {
            return Err(SyncError::Transport(
                "WebDAV URL has malformed IPv6 authority".to_owned(),
            ));
        };
        let host = host_raw.to_ascii_lowercase();
        if host.is_empty() || host.parse::<Ipv6Addr>().is_err() {
            return Err(SyncError::Transport(
                "WebDAV URL has invalid IPv6 host".to_owned(),
            ));
        }
        let port = if after_bracket.is_empty() {
            default_port
        } else if let Some(port_str) = after_bracket.strip_prefix(':') {
            parse_port(port_str)?
        } else {
            return Err(SyncError::Transport(
                "WebDAV URL has invalid IPv6 port suffix".to_owned(),
            ));
        };
        return Ok((host, port));
    }

    let (host_raw, port) = match authority.rsplit_once(':') {
        Some((h, port_str)) if !h.contains(':') => (h, parse_port(port_str)?),
        Some(_) => {
            return Err(SyncError::Transport(
                "WebDAV URL has unbracketed IPv6 host".to_owned(),
            ));
        }
        None => (authority, default_port),
    };
    let host = host_raw.to_ascii_lowercase();
    if host.is_empty() {
        return Err(SyncError::Transport("WebDAV URL host is empty".to_owned()));
    }
    Ok((host, port))
}

fn parse_port(port_str: &str) -> Result<u16, SyncError> {
    if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(SyncError::Transport(
            "WebDAV URL has invalid port".to_owned(),
        ));
    }
    let port = port_str
        .parse::<u16>()
        .map_err(|_| SyncError::Transport("WebDAV URL port out of range".to_owned()))?;
    if port == 0 {
        return Err(SyncError::Transport(
            "WebDAV URL port cannot be zero".to_owned(),
        ));
    }
    Ok(port)
}

fn normalize_url_path(raw: &str) -> String {
    // Empty segments are significant in signed object keys. Remove only literal dot segments.
    let mut segments = Vec::new();
    for part in raw.strip_prefix('/').unwrap_or(raw).split('/') {
        match part {
            "." => {}
            ".." => {
                segments.pop();
            }
            value => segments.push(value),
        }
    }
    if raw.ends_with("/.") || raw.ends_with("/..") {
        segments.push("");
    }
    format!("/{}", segments.join("/"))
}

pub(crate) fn extract_endpoint_host(lower_url: &str) -> &str {
    let after_scheme = lower_url
        .strip_prefix("http://")
        .or_else(|| lower_url.strip_prefix("https://"))
        .unwrap_or(lower_url);
    let authority = after_scheme.split('/').next().unwrap_or("");
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, right)| right);
    if let Some(bracketed) = host_port.strip_prefix('[') {
        bracketed.split(']').next().unwrap_or("")
    } else {
        host_port.split(':').next().unwrap_or("")
    }
}

pub(crate) fn is_loopback_endpoint(lower_url: &str) -> bool {
    let host = extract_endpoint_host(lower_url);
    matches!(host, "127.0.0.1" | "localhost" | "::1")
}

pub(crate) fn is_private_or_loopback_endpoint(lower_url: &str) -> bool {
    let host = extract_endpoint_host(lower_url);
    if host.is_empty() {
        return false;
    }
    if matches!(host, "localhost")
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".lan")
        || host.ends_with(".internal")
        || (!host.contains('.') && !host.contains(':'))
    {
        return true;
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        return match ip {
            IpAddr::V4(v4) => {
                let oct = v4.octets();
                v4.is_loopback()
                    || v4.is_private()
                    || v4.is_link_local()
                    || (oct[0] == 100 && (64..=127).contains(&oct[1]))
            }
            IpAddr::V6(v6) => {
                let seg0 = v6.segments()[0];
                v6.is_loopback() || (seg0 & 0xfe00) == 0xfc00 || (seg0 & 0xffc0) == 0xfe80
            }
        };
    }
    false
}

#[cfg(test)]
#[path = "webdav_redirect_tests.rs"]
mod tests;
