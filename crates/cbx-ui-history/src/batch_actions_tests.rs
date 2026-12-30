use super::*;
use cbx_content::apply_text_transform;
use cbx_domain::TextTransformKind;

#[test]
fn text_transforms_handle_cleaning_extensions_and_developer_naming() {
    let sample = "  Hello\t  World \r\n\n  Rust 2024  ";
    assert_eq!(
        apply_text_transform(sample, TextTransformKind::Trim),
        "Hello\t  World \r\n\n  Rust 2024"
    );
    assert_eq!(
        apply_text_transform(sample, TextTransformKind::SingleLine),
        "Hello World Rust 2024"
    );
    assert_eq!(
        apply_text_transform("AbC 剪贴板", TextTransformKind::Lowercase),
        "abc 剪贴板"
    );
    assert_eq!(
        apply_text_transform("AbC 剪贴板", TextTransformKind::Uppercase),
        "ABC 剪贴板"
    );
    assert_eq!(
        apply_text_transform("b\na\nb\n", TextTransformKind::DeduplicateSortLines),
        "a\nb"
    );
    assert_eq!(
        apply_text_transform("parseHTTPResponse", TextTransformKind::SnakeCase),
        "parse_http_response"
    );
}

#[test]
fn counterexample_favoriting_in_all_tab_with_hide_favorites_enabled_emits_toast() {
    assert!(should_notify_moved_to_favorites(true, true, false));
    // When `hide_favorites_in_all` is disabled or the item stays visible (e.g. search/group/favorites tab), skip toast.
    assert!(!should_notify_moved_to_favorites(true, false, false));
    assert!(!should_notify_moved_to_favorites(true, true, true));
    // Unfavoriting never claims the item moved into favorites.
    assert!(!should_notify_moved_to_favorites(false, true, false));
}

#[test]
fn property_moved_to_favorites_toast_fires_iff_favorited_hidden_and_absent_from_rows() {
    for now_fav in [false, true] {
        for hide_in_all in [false, true] {
            for still_visible in [false, true] {
                assert_eq!(
                    should_notify_moved_to_favorites(now_fav, hide_in_all, still_visible),
                    now_fav && hide_in_all && !still_visible,
                );
            }
        }
    }
}
