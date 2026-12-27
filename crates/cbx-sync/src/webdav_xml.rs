//! Validated WebDAV Depth: 1 directory responses.

use std::collections::BTreeMap;

use roxmltree::{Document, Node, ParsingOptions};
use ureq::http::Uri;

use crate::error::SyncError;
use crate::webdav::{RemoteFileMeta, webdav_status_error};

const DAV: &str = "DAV:";
const MAX_XML_NODES: u32 = 100_000;
const RESOURCE_TYPE: &str = "resourcetype";

fn malformed() -> SyncError {
    SyncError::Transport("invalid WebDAV directory response".into())
}

fn is_dav(node: Node<'_, '_>) -> bool {
    node.is_element() && matches!(node.tag_name().namespace(), Some(DAV) | None)
}

fn children<'a, 'input>(
    node: Node<'a, 'input>,
    name: &'static str,
) -> impl Iterator<Item = Node<'a, 'input>> {
    node.children()
        .filter(move |child| is_dav(*child) && child.tag_name().name() == name)
}

fn reject_foreign_name(node: Node<'_, '_>, name: &str) -> Result<(), SyncError> {
    if node
        .children()
        .any(|child| child.is_element() && child.tag_name().name() == name && !is_dav(child))
    {
        return Err(malformed());
    }
    Ok(())
}

fn single<'a, 'input>(
    node: Node<'a, 'input>,
    name: &'static str,
) -> Result<Option<Node<'a, 'input>>, SyncError> {
    reject_foreign_name(node, name)?;
    let mut found = children(node, name);
    let first = found.next();
    if found.next().is_some() {
        return Err(malformed());
    }
    Ok(first)
}

fn text<'a>(node: Node<'a, '_>) -> Result<&'a str, SyncError> {
    if node.children().any(|child| child.is_element()) {
        return Err(malformed());
    }
    let mut text = node.children().filter(Node::is_text);
    let value = text
        .next()
        .and_then(|part| part.text())
        .ok_or_else(malformed)?;
    if text.next().is_some() {
        return Err(malformed());
    }
    Ok(value.trim())
}

fn status(node: Node<'_, '_>) -> Result<u16, SyncError> {
    let mut words = text(node)?.split_ascii_whitespace();
    match (words.next(), words.next()) {
        (Some(version), Some(code)) if version.starts_with("HTTP/") && code.len() == 3 => code
            .parse()
            .ok()
            .filter(|code| (100..=599).contains(code))
            .ok_or_else(malformed),
        _ => Err(malformed()),
    }
}

fn path_segments(path: &str) -> Result<Vec<String>, SyncError> {
    let path = path.strip_prefix('/').ok_or_else(malformed)?;
    let path = path.strip_suffix('/').unwrap_or(path);
    if path.is_empty() {
        return Ok(Vec::new());
    }
    path.split('/').map(decode_segment).collect()
}

fn decode_segment(raw: &str) -> Result<String, SyncError> {
    let mut encoded = raw.bytes();
    let mut decoded = Vec::with_capacity(raw.len());
    while let Some(byte) = encoded.next() {
        if byte == b'%' {
            let high = encoded.next().and_then(|b| char::from(b).to_digit(16));
            let low = encoded.next().and_then(|b| char::from(b).to_digit(16));
            let (Some(high), Some(low)) = (high, low) else {
                return Err(malformed());
            };
            decoded.push((high * 16 + low) as u8);
        } else {
            decoded.push(byte);
        }
    }
    let decoded = String::from_utf8(decoded).map_err(|_| malformed())?;
    if matches!(decoded.as_str(), "" | "." | "..")
        || decoded
            .chars()
            .any(|ch| matches!(ch, '/' | '\\') || ch.is_control())
    {
        return Err(malformed());
    }
    Ok(decoded)
}

fn origin(uri: &Uri) -> Result<(&str, &str, u16), SyncError> {
    let scheme = uri.scheme_str().ok_or_else(malformed)?;
    let default_port = match scheme {
        "http" => 80,
        "https" => 443,
        _ => return Err(malformed()),
    };
    let authority = uri.authority().ok_or_else(malformed)?;
    if authority.as_str().contains('@') {
        return Err(malformed());
    }
    Ok((
        scheme,
        authority.host(),
        authority.port_u16().unwrap_or(default_port),
    ))
}

fn href_path(href: &str, request: &Uri) -> Result<Vec<String>, SyncError> {
    if href.starts_with("//") || href.contains(['?', '#']) {
        return Err(malformed());
    }
    if href.starts_with('/') {
        return path_segments(href);
    }
    let uri: Uri = href.parse().map_err(|_| malformed())?;
    let (scheme, host, port) = origin(&uri)?;
    let (expected_scheme, expected_host, expected_port) = origin(request)?;
    if scheme != expected_scheme
        || !host.eq_ignore_ascii_case(expected_host)
        || port != expected_port
    {
        return Err(malformed());
    }
    path_segments(uri.path())
}

fn record_failure(failure: &mut Option<SyncError>, error: SyncError) {
    match (&failure, &error) {
        (Some(SyncError::Unauthorized(_)), _) => (),
        (_, SyncError::Unauthorized(_)) | (None, _) => *failure = Some(error),
        (
            Some(SyncError::RateLimited {
                retry_after_secs: current,
                ..
            }),
            SyncError::RateLimited {
                retry_after_secs, ..
            },
        ) if retry_after_secs > current => *failure = Some(error),
        (Some(SyncError::RateLimited { .. }), _) => (),
        (_, SyncError::RateLimited { .. }) => *failure = Some(error),
        _ => (),
    }
}

fn response_error(
    status: u16,
    property: bool,
    resource_index: usize,
    retry_after: Option<&str>,
) -> SyncError {
    let op = if property {
        "PROPFIND property"
    } else {
        "PROPFIND resource"
    };
    match webdav_status_error(op, status, retry_after) {
        SyncError::Transport(_) => SyncError::RemotePartial {
            status,
            property,
            resource_index,
        },
        classified => classified,
    }
}

fn structural_text(node: Node<'_, '_>) -> Result<(), SyncError> {
    if node
        .children()
        .any(|child| child.is_text() && child.text().is_some_and(|text| !text.trim().is_empty()))
    {
        return Err(malformed());
    }
    Ok(())
}

fn propstat(
    response: Node<'_, '_>,
    resource_index: usize,
    retry_after: Option<&str>,
) -> Result<(bool, bool, RemoteFileMeta, Option<SyncError>), SyncError> {
    structural_text(response)?;
    reject_foreign_name(response, "propstat")?;
    let response_status = single(response, "status")?.map(status).transpose()?;
    let mut failure = response_status
        .filter(|code| !(200..300).contains(code))
        .map(|code| response_error(code, false, resource_index, retry_after));
    let mut is_collection = false;
    let mut collection_proven = false;
    let mut has_success = false;
    let mut optional_missing = false;
    let mut meta = RemoteFileMeta::default();
    for group in children(response, "propstat") {
        if response_status.is_some() {
            return Err(malformed());
        }
        structural_text(group)?;
        let properties = single(group, "prop")?.ok_or_else(malformed)?;
        structural_text(properties)?;
        // Older DAV dialects omit the status on a present property group.
        let explicit_status = single(group, "status")?.map(status).transpose()?;
        let has_properties = properties.children().any(is_dav);
        if explicit_status.is_none() && !has_properties {
            return Err(malformed());
        }
        let code = explicit_status.unwrap_or(200);
        if !(200..300).contains(&code) {
            // A 404 for a fingerprint is harmless once another group confirms a property.
            if code == 404 && has_properties && single(properties, RESOURCE_TYPE)?.is_none() {
                optional_missing = true;
            } else {
                record_failure(
                    &mut failure,
                    response_error(code, true, resource_index, retry_after),
                );
            }
            continue;
        }
        has_success |= has_properties;
        if let Some(kind) = single(properties, RESOURCE_TYPE)? {
            let collection = children(kind, "collection").next().is_some();
            is_collection |= collection;
            collection_proven |= collection && explicit_status.is_some();
        }
        if let Some(value) = single(properties, "getetag")? {
            meta.etag = value.text().map(str::to_owned);
        }
        if let Some(value) = single(properties, "getlastmodified")? {
            meta.last_modified = value.text().map(str::to_owned);
        }
        if let Some(value) = single(properties, "getcontentlength")? {
            meta.content_length = value.text().and_then(|s| s.trim().parse().ok());
        }
    }
    if optional_missing && !has_success {
        record_failure(
            &mut failure,
            response_error(404, true, resource_index, retry_after),
        );
    }
    Ok((is_collection, collection_proven, meta, failure))
}

/// Validates a complete listing and extracts regular direct children of the requested URL.
pub fn extract_webdav_propfind_entries(
    xml: &str,
    request_url: &str,
) -> Result<Vec<RemoteFileMeta>, SyncError> {
    parse_listing(xml, request_url, None).map(|(entries, _)| entries)
}

/// Validates a complete listing and extracts regular direct child filenames.
pub fn extract_webdav_propfind_filenames(
    xml: &str,
    request_url: &str,
) -> Result<Vec<String>, SyncError> {
    Ok(extract_webdav_propfind_entries(xml, request_url)?
        .into_iter()
        .map(|entry| entry.name)
        .collect())
}

pub(crate) fn parse_listing(
    xml: &str,
    request_url: &str,
    retry_after: Option<&str>,
) -> Result<(Vec<RemoteFileMeta>, bool), SyncError> {
    let options = ParsingOptions {
        nodes_limit: MAX_XML_NODES,
        ..Default::default()
    };
    let doc = Document::parse_with_options(xml.trim(), options).map_err(|_| malformed())?;
    let root = doc.root_element();
    if !is_dav(root) || root.tag_name().name() != "multistatus" {
        return Err(malformed());
    }
    structural_text(root)?;
    let request: Uri = request_url.parse().map_err(|_| malformed())?;
    let expected_path = path_segments(request.path())?;
    let mut entries = BTreeMap::new();
    let mut collection_confirmed = false;
    let mut failure = None;
    for (index, response) in root.children().filter(Node::is_element).enumerate() {
        if is_dav(response) && response.tag_name().name() == "responsedescription" {
            continue;
        }
        if !is_dav(response) || response.tag_name().name() != "response" {
            return Err(malformed());
        }
        let href = text(single(response, "href")?.ok_or_else(malformed)?)?;
        // Check status even for collections and for the requested directory itself.
        let (collection, collection_proven, mut entry, resource_failure) =
            propstat(response, index + 1, retry_after)?;
        let path = href_path(href, &request)?;
        if let Some(error) = resource_failure {
            record_failure(&mut failure, error);
            continue;
        }
        let [name] = path
            .strip_prefix(expected_path.as_slice())
            .ok_or_else(malformed)?
        else {
            if path == expected_path {
                if !collection && !href.ends_with('/') {
                    return Err(malformed());
                }
                collection_confirmed |= collection_proven;
                continue;
            }
            return Err(malformed());
        };
        if collection || href.ends_with('/') {
            continue;
        }
        entry.name.clone_from(name);
        if entries.insert(name.clone(), entry).is_some() {
            return Err(malformed());
        }
    }
    if let Some(error) = failure {
        return Err(error);
    }
    Ok((entries.into_values().collect(), collection_confirmed))
}
