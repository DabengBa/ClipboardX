//! Bilingual lookup over sorted, immutable UTF-8 slices.

use std::borrow::Cow;
use std::sync::atomic::{AtomicU8, Ordering};

const DATA: &str = include_str!(concat!(env!("OUT_DIR"), "/catalog.txt"));
static ROWS: &[[u32; 4]] = include!(concat!(env!("OUT_DIR"), "/offsets.rs"));

const LOCALE_ZH_CN: u8 = 0;
const LOCALE_EN_US: u8 = 1;

static ACTIVE_LOCALE: AtomicU8 = AtomicU8::new(LOCALE_ZH_CN);

/// Returns the list of bundled UI locale codes.
pub const fn available_locales() -> &'static [&'static str] {
    &["zh-CN", "en-US"]
}

/// Updates the process-wide active UI locale (`"zh-CN"` or `"en-US"`, defaulting to `"zh-CN"`).
pub fn set_locale(code: &str) {
    let next = if code.eq_ignore_ascii_case("en-US") || code.eq_ignore_ascii_case("en") {
        LOCALE_EN_US
    } else {
        LOCALE_ZH_CN
    };
    ACTIVE_LOCALE.store(next, Ordering::Release);
}

/// Returns the currently active UI locale code (`"zh-CN"` or `"en-US"`).
pub fn current_locale() -> &'static str {
    match ACTIVE_LOCALE.load(Ordering::Acquire) {
        LOCALE_EN_US => "en-US",
        _ => "zh-CN",
    }
}

/// Returns `true` when the active UI locale is Simplified Chinese (zero allocation).
pub fn is_zh_locale() -> bool {
    ACTIVE_LOCALE.load(Ordering::Acquire) != LOCALE_EN_US
}

/// Looks up `key` in the active locale (falling back to `zh-CN`, then returning `key` itself).
pub fn translate(key: &str) -> Cow<'static, str> {
    translate_in_locale(current_locale(), key)
}

/// Looks up `key` in an explicit `locale` without mutating process-wide state.
pub fn translate_in_locale(locale: &str, key: &str) -> Cow<'static, str> {
    let Ok(index) =
        ROWS.binary_search_by(|&[start, cn, _, _]| DATA[start as usize..cn as usize].cmp(key))
    else {
        return Cow::Owned(key.to_owned());
    };
    let [_, cn, us, end] = ROWS[index];
    if locale.eq_ignore_ascii_case("en-US") || locale.eq_ignore_ascii_case("en") {
        Cow::Borrowed(&DATA[us as usize..end as usize])
    } else {
        Cow::Borrowed(&DATA[cn as usize..us as usize])
    }
}

/// Looks up `key` in `locale` (or active locale when `None`) and replaces `%{name}` placeholders.
pub fn translate_args(
    locale: Option<&str>,
    key: &str,
    args: &[(&str, String)],
) -> Cow<'static, str> {
    let base = match locale {
        Some(loc) => translate_in_locale(loc, key),
        None => translate(key),
    };
    if args.is_empty() || !base.contains("%{") {
        return base;
    }
    // Scan the template only. Inserted paths and messages are literal text.
    let mut rest = base.as_ref();
    let mut rendered = String::with_capacity(rest.len());
    while let Some((prefix, token)) = rest.split_once("%{") {
        let Some((name, tail)) = token.split_once('}') else {
            break;
        };
        rendered.push_str(prefix);
        if let Some((_, value)) = args.iter().find(|(arg, _)| *arg == name) {
            rendered.push_str(value);
        } else {
            rendered.push_str("%{");
            rendered.push_str(name);
            rendered.push('}');
        }
        rest = tail;
    }
    rendered.push_str(rest);
    Cow::Owned(rendered)
}

/// Translates a dotted localization key with optional `locale = expr` and `name = value` bindings,
/// returning `std::borrow::Cow<'static, str>`.
#[macro_export]
macro_rules! t {
    ($key:expr) => {
        $crate::i18n::translate($key)
    };
    ($key:expr, locale = $loc:expr $(, $name:ident = $val:expr)* $(,)?) => {
        $crate::i18n::translate_args(
            Some($loc),
            $key,
            &[$((stringify!($name), ($val).to_string())),*],
        )
    };
    ($key:expr $(, $name:ident = $val:expr)+ $(,)?) => {
        $crate::i18n::translate_args(
            None,
            $key,
            &[$((stringify!($name), ($val).to_string())),*],
        )
    };
}

#[cfg(test)]
mod tests {
    use cbx_domain::{CapabilityBlockReason, CapabilityDegradeReason};

    use super::*;

    #[test]
    fn every_catalog_entry_is_borrowed_and_searchable_in_both_languages() {
        for &[start, cn, us, end] in ROWS {
            let key = &DATA[start as usize..cn as usize];
            for (locale, expected) in [
                ("zh-CN", &DATA[cn as usize..us as usize]),
                ("en-US", &DATA[us as usize..end as usize]),
            ] {
                assert!(
                    matches!(translate_in_locale(locale, key), Cow::Borrowed(s) if s == expected)
                );
            }
        }
        assert_eq!(translate_in_locale("unknown", "filter.all"), "全部");
        assert_eq!(translate_in_locale("en", "missing.key"), "missing.key");
    }

    #[test]
    fn interpolation_preserves_literal_tokens_in_inserted_values_and_missing_arguments() {
        for locale in available_locales() {
            let key = "app.startup_failed_message";
            let result = crate::t!(
                key,
                locale = locale,
                error = "literal %{logs_dir}",
                logs_dir = "logs"
            );
            assert!(result.contains("literal %{logs_dir}"));
            assert!(result.ends_with("logs"));
            assert!(crate::t!(key, locale = locale, error = "unknown").contains("%{logs_dir}"));
        }
    }

    #[test]
    fn translates_both_locales_and_interpolates_escaped_multiline_placeholders() {
        assert!(available_locales().contains(&"zh-CN"));
        assert!(available_locales().contains(&"en-US"));

        set_locale("zh-CN");
        assert_eq!(&*crate::t!("filter.all"), "全部");
        assert_eq!(&*crate::t!("search.count_items", count = 42), "42 条");

        set_locale("en-US");
        assert_eq!(&*crate::t!("filter.all"), "All");
        assert_eq!(&*crate::t!("search.count_items", count = 42), "42 items");

        let msg_zh = crate::t!(
            "app.startup_failed_message",
            locale = "zh-CN",
            error = "disk locked",
            logs_dir = "/tmp/cbx"
        );
        assert!(msg_zh.contains('\n'));
        assert!(msg_zh.contains("disk locked"));
        assert!(msg_zh.contains("/tmp/cbx"));

        set_locale("zh-CN");
    }

    #[test]
    fn all_structured_capability_reasons_resolve_in_both_locales() {
        let degrade_reasons = [
            CapabilityDegradeReason::RequiresCompositorSupport,
            CapabilityDegradeReason::RequiresPortalPermission,
            CapabilityDegradeReason::RequiresAccessibilityPermission,
            CapabilityDegradeReason::RequiresClipboardAccessPermission,
            CapabilityDegradeReason::AdaptivePollingFallback,
            CapabilityDegradeReason::WaylandXWaylandBridge,
            CapabilityDegradeReason::VolatileAppSigningIdentity,
            CapabilityDegradeReason::UnprotectedLocalFallback,
            CapabilityDegradeReason::RdpOrVirtualSession,
        ];
        let block_reasons = [
            CapabilityBlockReason::MissingAccessibilityPermission,
            CapabilityBlockReason::ClipboardAccessDenied,
            CapabilityBlockReason::CompositorProtocolMissing,
            CapabilityBlockReason::WaylandFocusIsolation,
            CapabilityBlockReason::WaylandGlobalHotkeyRestricted,
            CapabilityBlockReason::WaylandDragProtocolUnavailable,
            CapabilityBlockReason::SecureEventInputActive,
            CapabilityBlockReason::UnsupportedByDisplayServer,
            CapabilityBlockReason::ClipboardWatchUnavailable,
        ];

        for key in degrade_reasons
            .iter()
            .map(|r| r.locale_key())
            .chain(block_reasons.iter().map(|r| r.locale_key()))
        {
            let zh = translate_in_locale("zh-CN", key);
            let en = translate_in_locale("en-US", key);
            assert!(
                !zh.trim().is_empty() && &*zh != key,
                "missing zh-CN for {key}"
            );
            assert!(
                !en.trim().is_empty() && &*en != key,
                "missing en-US for {key}"
            );
        }

        let tahoe_zh = translate_in_locale(
            "zh-CN",
            CapabilityDegradeReason::RequiresClipboardAccessPermission.locale_key(),
        );
        let tahoe_en = translate_in_locale(
            "en-US",
            CapabilityDegradeReason::RequiresClipboardAccessPermission.locale_key(),
        );
        assert!(tahoe_zh.contains("系统设置 → 隐私与安全性 → 从其他 App 粘贴 → 允许"));
        assert!(
            tahoe_en
                .contains("System Settings → Privacy & Security → Paste from Other Apps → Allow")
        );
    }
}
