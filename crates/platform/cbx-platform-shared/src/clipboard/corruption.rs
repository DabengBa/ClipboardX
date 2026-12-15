//! Atomic single-lock clipboard text snapshot contract and deterministic self-healing against
//! Windows `CF_LOCALE` / `CF_HTML` UTF-16LE cross-format misreads.

use std::time::Duration;

use super::html_codec::{extract_visible_text_from_html, is_cf_html_header_line};

/// Consistent text/rich-text snapshot captured inside a single OS clipboard lock.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AtomicClipboardTextSnapshot {
    /// OS clipboard sequence counter observed inside the lock, when supported.
    pub sequence: Option<u64>,
    /// Raw `CF_UNICODETEXT` bytes up to (excluding) the first NUL UTF-16 code unit.
    pub plain_utf16_le_bytes: Option<Vec<u8>>,
    /// Decoded UTF-8 plain text truncated cleanly at the first NUL terminator.
    pub plain_text: Option<String>,
    /// Decoded UTF-8 HTML payload (`HTML Format`), when available.
    pub html_raw: Option<String>,
    /// Decoded RTF payload (`Rich Text Format`), when available.
    pub rtf_raw: Option<String>,
    /// 32-bit Windows `CF_LOCALE` LCID (e.g. `0x0804` for `zh-CN`), when advertised.
    pub locale_lcid: Option<u32>,
}

/// Outcome of an atomic single-lock clipboard text snapshot attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AtomicTextSnapshotResult {
    /// Platform does not use the atomic single-lock text snapshot path; use standard reader.
    Unsupported,
    /// Platform supports atomic snapshots, but the clipboard lock was contended or the sequence
    /// counter changed mid-read; caller must retry rather than falling back to multi-lock reads.
    RetryableFailure,
    /// Consistent snapshot captured within a single OS clipboard lock.
    Snapshot(AtomicClipboardTextSnapshot),
}

/// Deterministic classification of cross-format Windows clipboard corruption where raw bytes from
/// `CF_LOCALE` (4-byte LCID) or `CF_HTML` (UTF-8 `Version:0.9\r\nStartHTML:...`) were decoded as
/// UTF-16LE text.
#[derive(Debug, PartialEq, Eq)]
pub enum WindowsPlainTextCorruption {
    /// UTF-8 `CF_HTML` bytes were decoded as UTF-16LE.
    CfHtmlHeaderMisreadAsUtf16 { recovered_html: String },
    /// Single character matches the clipboard's `CF_LOCALE` LCID (e.g. `0x0804` -> `ࠄ`).
    LocaleLcidMisread { lcid: u32, html_contradicts: bool },
}

/// Validated resolution outcome after self-healing an atomic text snapshot.
#[derive(Debug, PartialEq, Eq)]
pub enum AtomicTextResolution {
    Ready {
        plain: Option<String>,
        html: Option<String>,
        rtf: Option<String>,
    },
    SkipCorrupted,
}

fn utf16_le_bytes_of_str(text: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(text.len().saturating_mul(2));
    for unit in text.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes
}

fn is_cf_html_ascii_prefix(raw_bytes: &[u8]) -> bool {
    let end = raw_bytes
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(raw_bytes.len());
    let prefix = &raw_bytes[..end.min(512)];
    let Ok(ascii_head) = std::str::from_utf8(prefix) else {
        return false;
    };
    let trimmed = ascii_head
        .strip_prefix('\u{FEFF}')
        .unwrap_or(ascii_head)
        .trim_start_matches([' ', '\t', '\r', '\n']);
    let mut saw_version = false;
    let mut saw_start_html = false;
    let mut saw_other_cf_header = false;
    for line in trimmed.lines().take(8) {
        let clean = line.trim_end_matches('\r').trim();
        if clean.is_empty() || !is_cf_html_header_line(clean) {
            break;
        }
        if let Some((key, _)) = clean.split_once(':') {
            let key = key.trim();
            if key.eq_ignore_ascii_case("Version") {
                saw_version = true;
            } else if key.eq_ignore_ascii_case("StartHTML") {
                saw_start_html = true;
            } else {
                saw_other_cf_header = true;
            }
        }
    }
    (saw_version && (saw_start_html || saw_other_cf_header))
        || (saw_start_html && saw_other_cf_header)
}

/// Returns `true` when `cp` (matching the low 16 bits of a Windows `CF_LOCALE` LCID) falls in a
/// non-everyday / Samaritan / unassigned Unicode block that is overwhelmingly an artifact of
/// misreading a 4-byte `CF_LOCALE` `DWORD` as UTF-16LE rather than a literal single-character copy
/// (e.g. `0x0804` Samaritan letter `ࠄ` for `zh-CN`), while explicitly protecting valid everyday
/// script blocks such as Cyrillic (`U+0400..=U+04FF`, e.g. `'Й'` `0x0419` under `ru-RU` LCID).
const fn is_unrecoverable_locale_artifact_codepoint(cp: u32) -> bool {
    // 0x0800..=0x083F is Samaritan (includes zh-CN 0x0804, en-GB 0x0809, fr-BE 0x080C, etc.).
    // Everyday scripts such as Cyrillic (0x0400..=0x04FF, e.g. 'Й' = 0x0419) are protected unless
    // accompanying HTML explicitly contradicts the single character.
    matches!(cp, 0x0800..=0x083F)
}

/// Detects corrupted Windows plain-text strings originating from `CF_HTML` or `CF_LOCALE` bytes.
pub fn detect_corrupted_windows_plain_text(
    plain: &str,
    raw_utf16_le: Option<&[u8]>,
    html: Option<&str>,
    locale_lcid: Option<u32>,
) -> Option<WindowsPlainTextCorruption> {
    if plain.is_empty() {
        return None;
    }

    let owned_bytes;
    let candidate_bytes = match raw_utf16_le {
        Some(bytes) if !bytes.is_empty() => bytes,
        _ => {
            owned_bytes = utf16_le_bytes_of_str(plain);
            &owned_bytes
        }
    };
    if is_cf_html_ascii_prefix(candidate_bytes) {
        let end = candidate_bytes
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(candidate_bytes.len());
        let recovered_html = String::from_utf8_lossy(&candidate_bytes[..end]).into_owned();
        return Some(WindowsPlainTextCorruption::CfHtmlHeaderMisreadAsUtf16 { recovered_html });
    }

    let mut chars = plain.chars();
    if let (Some(ch), None) = (chars.next(), chars.next()) {
        let cp = ch as u32;
        let is_cjk = (0x4E00..=0x9FFF).contains(&cp);
        // Verify exact 2-byte UTF-16LE payload matching the low 16 bits of `CF_LOCALE`.
        let exact_lcid_bytes = raw_utf16_le
            .is_none_or(|raw| raw.len() == 2 && u16::from_le_bytes([raw[0], raw[1]]) as u32 == cp);
        if exact_lcid_bytes
            && cp >= 0x0400
            && !is_cjk
            && let Some(lcid) = locale_lcid
            && (lcid & 0xFFFF) == cp
        {
            let html_contradicts = html.is_some_and(|h| {
                extract_visible_text_from_html(h).is_some_and(|text| text != plain)
                    || (is_unrecoverable_locale_artifact_codepoint(cp) && !h.trim().is_empty())
            });
            let unrecoverable_locale_artifact =
                html_contradicts || is_unrecoverable_locale_artifact_codepoint(cp);
            if unrecoverable_locale_artifact {
                return Some(WindowsPlainTextCorruption::LocaleLcidMisread {
                    lcid,
                    html_contradicts: unrecoverable_locale_artifact,
                });
            }
        }
    }

    None
}

/// Validates and self-heals a Windows atomic clipboard text snapshot using bounded retries and
/// accompanying HTML fallback recovery.
pub fn resolve_atomic_text_snapshot<R, S>(
    initial: AtomicClipboardTextSnapshot,
    mut reread: R,
    mut sleep_fn: S,
) -> AtomicTextResolution
where
    R: FnMut() -> Option<AtomicClipboardTextSnapshot>,
    S: FnMut(Duration),
{
    const CORRUPTION_RETRY_BACKOFFS_MS: [u64; 2] = [35, 60];

    let mut current = initial;
    let mut corruption = current.plain_text.as_deref().and_then(|plain| {
        detect_corrupted_windows_plain_text(
            plain,
            current.plain_utf16_le_bytes.as_deref(),
            current.html_raw.as_deref(),
            current.locale_lcid,
        )
    });

    if corruption.is_some() {
        for delay_ms in CORRUPTION_RETRY_BACKOFFS_MS {
            sleep_fn(Duration::from_millis(delay_ms));
            let Some(next) = reread() else {
                continue;
            };
            let next_corruption = next.plain_text.as_deref().and_then(|plain| {
                detect_corrupted_windows_plain_text(
                    plain,
                    next.plain_utf16_le_bytes.as_deref(),
                    next.html_raw.as_deref(),
                    next.locale_lcid,
                )
            });
            current = next;
            corruption = next_corruption;
            if corruption.is_none() {
                break;
            }
        }
    }

    match corruption {
        None => AtomicTextResolution::Ready {
            plain: current.plain_text,
            html: current.html_raw,
            rtf: current.rtf_raw,
        },
        Some(WindowsPlainTextCorruption::CfHtmlHeaderMisreadAsUtf16 { recovered_html }) => {
            let effective_html = current.html_raw.or(Some(recovered_html));
            if let Some(recovered_plain) = effective_html
                .as_deref()
                .and_then(extract_visible_text_from_html)
            {
                tracing::warn!(
                    reason = "cf_html_utf16_misread",
                    "recovered corrupted Windows clipboard plain text from accompanying CF_HTML"
                );
                AtomicTextResolution::Ready {
                    plain: Some(recovered_plain),
                    html: effective_html,
                    rtf: current.rtf_raw,
                }
            } else {
                tracing::warn!(
                    reason = "cf_html_utf16_misread_unrecoverable",
                    "skipping corrupted Windows clipboard text whose UTF-16LE payload is a CF_HTML header"
                );
                AtomicTextResolution::SkipCorrupted
            }
        }
        Some(WindowsPlainTextCorruption::LocaleLcidMisread {
            lcid,
            html_contradicts,
        }) => {
            if let Some(recovered_plain) = current
                .html_raw
                .as_deref()
                .and_then(extract_visible_text_from_html)
                .filter(|text| Some(text.as_str()) != current.plain_text.as_deref())
            {
                tracing::warn!(
                    reason = "cf_locale_lcid_misread",
                    lcid,
                    "recovered Windows clipboard plain text corrupted by CF_LOCALE bytes from HTML"
                );
                AtomicTextResolution::Ready {
                    plain: Some(recovered_plain),
                    html: current.html_raw,
                    rtf: current.rtf_raw,
                }
            } else if html_contradicts {
                tracing::warn!(
                    reason = "cf_locale_lcid_misread_unrecoverable",
                    lcid,
                    "skipping Windows clipboard entry corrupted by CF_LOCALE bytes"
                );
                AtomicTextResolution::SkipCorrupted
            } else {
                AtomicTextResolution::Ready {
                    plain: current.plain_text,
                    html: current.html_raw,
                    rtf: current.rtf_raw,
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_and_recovers_cf_html_utf16le_mojibake_without_false_positives() {
        let cf_html_ascii = concat!(
            "Version:0.9\r\n",
            "StartHTML:0000000105\r\n",
            "EndHTML:0000000240\r\n",
            "StartFragment:0000000141\r\n",
            "EndFragment:0000000204\r\n",
            "<html><body><!--StartFragment--><span>Real Copied Text</span><!--EndFragment--></body></html>"
        );
        let (pairs, _) = cf_html_ascii.as_bytes().as_chunks::<2>();
        let units: Vec<u16> = pairs.iter().map(|p| u16::from_le_bytes(*p)).collect();
        let mojibake = String::from_utf16_lossy(&units);
        assert!(mojibake.starts_with("敖獲潩"));

        let snap = AtomicClipboardTextSnapshot {
            sequence: Some(42),
            plain_utf16_le_bytes: Some(cf_html_ascii.as_bytes().to_vec()),
            plain_text: Some(mojibake),
            html_raw: None,
            rtf_raw: None,
            locale_lcid: Some(0x0804),
        };
        let mut retries = 0usize;
        let res = resolve_atomic_text_snapshot(
            snap,
            || {
                retries += 1;
                None
            },
            |_| {},
        );
        assert_eq!(retries, 2);
        assert!(matches!(res, AtomicTextResolution::Ready { .. }));
        if let AtomicTextResolution::Ready { plain, html, .. } = res {
            assert_eq!(plain.as_deref(), Some("Real Copied Text"));
            assert!(
                html.as_deref()
                    .is_some_and(|h| h.contains("Real Copied Text"))
            );
        }

        assert_eq!(
            detect_corrupted_windows_plain_text(cf_html_ascii, None, None, Some(0x0804)),
            None
        );
    }

    #[test]
    fn detects_and_heals_cf_locale_misread_via_retry_or_html_without_blocking_literal_char() {
        let transient = AtomicClipboardTextSnapshot {
            sequence: Some(10),
            plain_utf16_le_bytes: Some(vec![0x04, 0x08]),
            plain_text: Some("\u{0804}".to_owned()),
            html_raw: Some(
                "<html><body><!--StartFragment-->你好世界<!--EndFragment--></body></html>"
                    .to_owned(),
            ),
            rtf_raw: None,
            locale_lcid: Some(0x0804),
        };
        let healed_by_retry = resolve_atomic_text_snapshot(
            transient,
            || {
                Some(AtomicClipboardTextSnapshot {
                    sequence: Some(10),
                    plain_utf16_le_bytes: None,
                    plain_text: Some("你好世界".to_owned()),
                    html_raw: Some(
                        "<html><body><!--StartFragment-->你好世界<!--EndFragment--></body></html>"
                            .to_owned(),
                    ),
                    rtf_raw: None,
                    locale_lcid: Some(0x0804),
                })
            },
            |_| {},
        );
        assert!(matches!(
            healed_by_retry,
            AtomicTextResolution::Ready {
                plain: Some(ref p),
                ..
            } if p == "你好世界"
        ));

        let persistent = AtomicClipboardTextSnapshot {
            sequence: Some(11),
            plain_utf16_le_bytes: Some(vec![0x04, 0x08]),
            plain_text: Some("\u{0804}".to_owned()),
            html_raw: Some(
                "<html><body><!--StartFragment-->Kettu chat message<!--EndFragment--></body></html>"
                    .to_owned(),
            ),
            rtf_raw: None,
            locale_lcid: Some(0x0804),
        };
        let healed_by_html = resolve_atomic_text_snapshot(persistent, || None, |_| {});
        assert!(matches!(
            healed_by_html,
            AtomicTextResolution::Ready {
                plain: Some(ref p),
                ..
            } if p == "Kettu chat message"
        ));

        let unrecoverable_zh_locale = AtomicClipboardTextSnapshot {
            sequence: Some(12),
            plain_utf16_le_bytes: Some(vec![0x04, 0x08]),
            plain_text: Some("\u{0804}".to_owned()),
            html_raw: None,
            rtf_raw: None,
            locale_lcid: Some(0x0804),
        };
        assert_eq!(
            resolve_atomic_text_snapshot(unrecoverable_zh_locale, || None, |_| {}),
            AtomicTextResolution::SkipCorrupted
        );

        for literal in ["中", "好", "A", "1"] {
            let normal = AtomicClipboardTextSnapshot {
                sequence: Some(13),
                plain_utf16_le_bytes: None,
                plain_text: Some(literal.to_owned()),
                html_raw: None,
                rtf_raw: None,
                locale_lcid: Some(0x0804),
            };
            assert_eq!(
                resolve_atomic_text_snapshot(normal, || None, |_| {}),
                AtomicTextResolution::Ready {
                    plain: Some(literal.to_owned()),
                    html: None,
                    rtf: None,
                }
            );
        }
    }

    #[test]
    fn counterexample_cyrillic_single_char_0419_is_never_falsely_dropped_under_russian_lcid() {
        // Russian LCID is 0x0419, which coincides with the valid Cyrillic uppercase letter 'Й' (U+0419).
        // Copying a literal "Й" with no contradicting HTML must be preserved without retries or drops.
        let literal_cyrillic = AtomicClipboardTextSnapshot {
            sequence: Some(77),
            plain_utf16_le_bytes: Some(vec![0x19, 0x04]),
            plain_text: Some("Й".to_owned()),
            html_raw: None,
            rtf_raw: None,
            locale_lcid: Some(0x0419),
        };
        let mut retry_calls = 0usize;
        let out = resolve_atomic_text_snapshot(
            literal_cyrillic,
            || {
                retry_calls += 1;
                None
            },
            |_| {},
        );
        assert_eq!(retry_calls, 0);
        assert_eq!(
            out,
            AtomicTextResolution::Ready {
                plain: Some("Й".to_owned()),
                html: None,
                rtf: None,
            }
        );

        // When accompanying HTML explicitly holds a different text, however, 0x0419 IS healed from HTML.
        let corrupted_with_html = AtomicClipboardTextSnapshot {
            sequence: Some(78),
            plain_utf16_le_bytes: Some(vec![0x19, 0x04]),
            plain_text: Some("Й".to_owned()),
            html_raw: Some(
                "<html><body><!--StartFragment-->Привет мир<!--EndFragment--></body></html>"
                    .to_owned(),
            ),
            rtf_raw: None,
            locale_lcid: Some(0x0419),
        };
        let healed = resolve_atomic_text_snapshot(corrupted_with_html, || None, |_| {});
        assert!(matches!(
            healed,
            AtomicTextResolution::Ready {
                plain: Some(ref text),
                ..
            } if text == "Привет мир"
        ));
    }
}
