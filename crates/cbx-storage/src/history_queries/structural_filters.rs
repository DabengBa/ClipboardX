//! SQL predicates for structural history filters.

use cbx_domain::{FilterTab, GroupId};

use super::{escape_like_token, has_non_ascii_cased_char};

pub(super) fn append_base_filter_clauses(
    tab: FilterTab,
    group_id: Option<GroupId>,
    exclude_favorites: bool,
    clauses: &mut Vec<String>,
    bind_vals: &mut Vec<rusqlite::types::Value>,
) {
    clauses.push("c.lifecycle_state = 'active'".to_owned());

    match tab {
        FilterTab::All | FilterTab::Accounts => {}
        FilterTab::Text => clauses.push("(c.kind = 'text' OR c.kind = 'rich_text')".to_owned()),
        FilterTab::Image => clauses.push("c.kind = 'image'".to_owned()),
        FilterTab::Code => {
            clauses.push(
                "(c.detected_subtype = 'code' OR c.detected_subtype = 'json' OR c.detected_subtype = 'jwt')"
                    .to_owned(),
            );
        }
        FilterTab::Color => clauses.push("c.detected_subtype = 'color'".to_owned()),
        FilterTab::Files => clauses.push("c.kind = 'files'".to_owned()),
        FilterTab::Favorites => clauses.push("c.is_pinned = 1".to_owned()),
    }

    if exclude_favorites {
        clauses.push("c.is_pinned = 0".to_owned());
    }

    if let Some(gid) = group_id {
        bind_vals.push(rusqlite::types::Value::Integer(gid.0));
        clauses.push(format!("c.group_id = ?{}", bind_vals.len()));
    }
}

pub(super) fn append_tag_filter_clauses(
    tag_filters: &[Vec<String>],
    clauses: &mut Vec<String>,
    bind_vals: &mut Vec<rusqlite::types::Value>,
) {
    for group in tag_filters {
        if group.is_empty() {
            continue;
        }
        let unicode = group.iter().any(|t| has_non_ascii_cased_char(t));
        let mut placeholders = Vec::with_capacity(group.len());
        for tag in group {
            let folded = if unicode {
                tag.to_lowercase()
            } else {
                tag.to_ascii_lowercase()
            };
            bind_vals.push(rusqlite::types::Value::Text(folded));
            placeholders.push(format!("?{}", bind_vals.len()));
        }
        let placeholders = placeholders.join(", ");
        if unicode {
            clauses.push(format!(
                "EXISTS (SELECT 1 FROM item_tags it WHERE it.item_id = c.id AND it.tag_id IN
                         (SELECT t.id FROM tags t WHERE cbx_unicode_lower(t.name) IN ({placeholders})))"
            ));
        } else {
            clauses.push(format!(
                "EXISTS (SELECT 1 FROM item_tags it JOIN tags t ON t.id = it.tag_id WHERE it.item_id = c.id AND LOWER(t.name) IN ({placeholders}))"
            ));
        }
    }
}

pub(super) fn append_app_filter_clause(
    app_filter: Option<&str>,
    clauses: &mut Vec<String>,
    bind_vals: &mut Vec<rusqlite::types::Value>,
) {
    let Some(app_raw) = app_filter.map(str::trim).filter(|s| !s.is_empty()) else {
        return;
    };
    if has_non_ascii_cased_char(app_raw) {
        bind_vals.push(rusqlite::types::Value::Text(app_raw.to_lowercase()));
        clauses.push(format!(
            "cbx_unicode_contains(c.source_app_name, ?{})",
            bind_vals.len()
        ));
    } else {
        let escaped = escape_like_token(app_raw);
        bind_vals.push(rusqlite::types::Value::Text(format!("%{escaped}%")));
        let idx = bind_vals.len();
        clauses.push(format!(
            "COALESCE(c.source_app_name, '') LIKE ?{idx} ESCAPE '\\'"
        ));
    }
}
