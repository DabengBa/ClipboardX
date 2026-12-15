//! XKB keymap parser for Wayland EIS (`ei_keyboard.keymap`) dynamic `'v'` evdev keycode mapping.
//!
//! Resolves the physical Linux `evdev` keycode that produces lowercase/uppercase `'v'` on the
//! compositor's active keyboard layout (QWERTY, Dvorak, Colemak, AZERTY, Workman, etc.) so
//! synthetic Wayland `Ctrl+V` / `Ctrl+Shift+V` paste works regardless of keyboard layout.

use std::collections::HashMap;

/// Default Linux `evdev` keycode for `KEY_V` (`47`, corresponding to XKB keycode `55` on QWERTY).
#[cfg(test)]
pub const DEFAULT_EVDEV_KEY_V: u32 = 47;

/// XKB keycodes add a fixed offset of 8 over Linux `evdev` keycodes (`xkb = evdev + 8`).
const XKB_TO_EVDEV_OFFSET: u32 = 8;

/// Resolves the Linux `evdev` keycode corresponding to lowercase `'v'` (or `'V'`) from a compiled
/// XKB keymap text (`xkb_keymap { xkb_keycodes ... xkb_symbols ... }`), returning `None` when the
/// keymap omits a Latin `'v'` binding (e.g. pure non-Latin layout) so callers fall back safely.
pub fn resolve_evdev_v_keycode_from_xkb_keymap(keymap_text: &str) -> Option<u32> {
    let keycodes = parse_xkb_keycodes_section(keymap_text);
    if keycodes.is_empty() {
        return None;
    }

    let symbols_start = keymap_text.find("xkb_symbols")?;
    let symbols_slice = &keymap_text[symbols_start..];
    let mut best_fallback: Option<u32> = None;

    for raw_line in symbols_slice.lines() {
        let trimmed = raw_line.trim();
        let Some(after_key) = trimmed.strip_prefix("key") else {
            continue;
        };
        if !after_key
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_whitespace() || c == '<')
        {
            continue;
        }
        let Some(lt) = after_key.find('<') else {
            continue;
        };
        let rest_after_lt = &after_key[lt + 1..];
        let Some(gt) = rest_after_lt.find('>') else {
            continue;
        };
        let key_name = rest_after_lt[..gt].trim();
        let Some(&xkb_code) = keycodes.get(key_name) else {
            continue;
        };
        if xkb_code <= XKB_TO_EVDEV_OFFSET {
            continue;
        }
        let evdev_code = xkb_code - XKB_TO_EVDEV_OFFSET;
        let body = &rest_after_lt[gt + 1..];

        // Inspect every `[ ... ]` group in the key statement; prefer a primary level-0 lowercase `v`.
        let mut search = body;
        while let Some(open_br) = search.find('[') {
            let after_open = &search[open_br + 1..];
            let Some(close_br) = after_open.find(']') else {
                break;
            };
            let group_content = &after_open[..close_br];
            let mut syms = group_content.split(',').map(str::trim);
            if let Some(level0) = syms.next() {
                if level0 == "v" {
                    return Some(evdev_code);
                }
                if level0 == "V" && best_fallback.is_none() {
                    best_fallback = Some(evdev_code);
                }
            }
            if best_fallback.is_none() && syms.any(|s| s == "v" || s == "V") {
                best_fallback = Some(evdev_code);
            }
            search = &after_open[close_br + 1..];
        }
    }

    best_fallback
}

fn parse_xkb_keycodes_section(keymap_text: &str) -> HashMap<&str, u32> {
    let mut map = HashMap::new();
    let Some(start) = keymap_text.find("xkb_keycodes") else {
        return map;
    };
    let section = &keymap_text[start..];
    let mut aliases: Vec<(&str, &str)> = Vec::new();
    let mut brace_depth = 0usize;
    let mut entered = false;

    for raw_line in section.lines() {
        let line = raw_line.trim();
        for ch in line.chars() {
            if ch == '{' {
                brace_depth += 1;
                entered = true;
            } else if ch == '}' {
                brace_depth = brace_depth.saturating_sub(1);
            }
        }
        if entered && brace_depth == 0 {
            break;
        }
        if let Some(after_alias) = line.strip_prefix("alias") {
            let mut parts = after_alias.split('=');
            if let (Some(lhs), Some(rhs)) = (parts.next(), parts.next())
                && let (Some(alias_name), Some(target_name)) =
                    (extract_angle_token(lhs), extract_angle_token(rhs))
            {
                aliases.push((alias_name, target_name));
            }
            continue;
        }
        if line.starts_with('<')
            && let Some((lhs, rhs)) = line.split_once('=')
            && let Some(name) = extract_angle_token(lhs)
        {
            let digits = rhs.trim().trim_end_matches(';').trim();
            if let Ok(code) = digits.parse::<u32>() {
                map.insert(name, code);
            }
        }
    }

    for (alias_name, target_name) in aliases {
        if let Some(&code) = map.get(target_name) {
            map.entry(alias_name).or_insert(code);
        }
    }
    map
}

fn extract_angle_token(raw: &str) -> Option<&str> {
    let lt = raw.find('<')?;
    let rest = &raw[lt + 1..];
    let gt = rest.find('>')?;
    let token = rest[..gt].trim();
    (!token.is_empty()).then_some(token)
}

/// Reads up to `max_bytes` from an `ei_keyboard.keymap` file descriptor (`XKB_V1`) on Linux and
/// extracts the active `'v'` `evdev` keycode without modifying caller offsets permanently.
#[cfg(target_os = "linux")]
pub(crate) fn read_evdev_v_from_keymap_fd(
    fd: std::os::fd::OwnedFd,
    size_bytes: u32,
) -> Option<u32> {
    use std::io::Read;

    const MAX_KEYMAP_BYTES: usize = 512 * 1024;
    let limit = (size_bytes as usize).min(MAX_KEYMAP_BYTES);
    if limit == 0 {
        return None;
    }
    let file = std::fs::File::from(fd);
    let mut buf = Vec::with_capacity(limit.min(64 * 1024));
    let _ = file.take(limit as u64).read_to_end(&mut buf);
    let text = String::from_utf8_lossy(&buf);
    resolve_evdev_v_keycode_from_xkb_keymap(&text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counterexample_dvorak_xkb_keymap_maps_v_to_evdev_52_instead_of_qwerty_47() {
        let dvorak = r#"
xkb_keymap {
    xkb_keycodes "(unnamed)" {
        <AB04> = 55;
        <AB09> = 60;
    };
    xkb_symbols "(unnamed)" {
        key <AB04> { [ k, K ] };
        key <AB09> { [ v, V ] };
    };
};
"#;
        // On Dvorak, 'v' sits on physical '.' (`<AB09> = 60` -> evdev `52`).
        assert_eq!(resolve_evdev_v_keycode_from_xkb_keymap(dvorak), Some(52));
    }

    #[test]
    fn property_qwerty_colemak_alias_and_non_latin_keymaps_resolve_accurately() {
        let qwerty_with_alias = r#"
xkb_keymap {
    xkb_keycodes "evdev" {
        <AB04> = 55;
        alias <LATV> = <AB04>;
    };
    xkb_symbols "pc+us" {
        key <LATV> { [ v, V ] };
    };
};
"#;
        assert_eq!(
            resolve_evdev_v_keycode_from_xkb_keymap(qwerty_with_alias),
            Some(DEFAULT_EVDEV_KEY_V)
        );

        let cyrillic_only = r#"
xkb_keymap {
    xkb_keycodes "evdev" {
        <AB04> = 55;
    };
    xkb_symbols "pc+ru" {
        key <AB04> { [ Cyrillic_em, Cyrillic_EM ] };
    };
};
"#;
        assert_eq!(resolve_evdev_v_keycode_from_xkb_keymap(cyrillic_only), None);
        assert_eq!(resolve_evdev_v_keycode_from_xkb_keymap("corrupted"), None);
    }
}
