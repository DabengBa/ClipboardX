//! Multi-dimensional query parsing, bounded regex evaluation, hybrid frecency and
//! foreground-application ranking fusion, and streaming UTF-8 highlight range extraction.

use std::time::{SystemTime, UNIX_EPOCH};

use cbx_content::query::{
    ParsedQuery, compile_safe_regex, find_first_case_insensitive_range, tags_match_filter_groups,
};
use cbx_domain::{ClipKind, ClipSummary, FilterTab, SmartSubtype};
use cbx_storage::SearchCandidate;
use nucleo_matcher::pattern::{AtomKind, CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};

use crate::search_match::{
    all_tokens_ascii_subsequence_ci, compute_active_app_boost_fast, contains_ci, eq_ci,
    exact_or_prefix_bonus_ci,
};

/// Runtime ranking context for hybrid frecency and foreground-app contextual search fusion.
#[derive(Debug, Clone, Copy, Default)]
pub struct SearchContext<'a> {
    pub active_app: Option<&'a str>,
    pub now_ms: i64,
}

/// Evaluates full search candidates (including complete `search_text` and `pinyin_index`),
/// ranking exact, alias, title, body, pinyin, OCR, and fuzzy hits with frecency decay while
/// keeping independently top-pinned items pinned at the top.
pub fn filter_and_rank_candidates(
    candidates: Vec<SearchCandidate>,
    parsed: &ParsedQuery,
) -> Vec<ClipSummary> {
    let sys_now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let max_cand_ts = candidates
        .iter()
        .map(|c| {
            c.last_pasted_at_ms
                .unwrap_or(c.summary.updated_at_ms)
                .max(c.summary.updated_at_ms)
        })
        .max()
        .unwrap_or(sys_now_ms);
    let now_ms = sys_now_ms.max(max_cand_ts);
    filter_and_rank_candidates_with_context(
        candidates,
        parsed,
        SearchContext {
            active_app: None,
            now_ms,
        },
    )
}

#[derive(Clone, Copy)]
enum SnippetSource<'a> {
    None,
    RegexSearch(usize, usize),
    RegexDerived(usize, usize),
    DeepToken(&'a str),
    DerivedToken(&'a str),
    OcrToken(&'a str),
}

struct ScoredCandidateRef<'a> {
    score: i64,
    cand: &'a SearchCandidate,
    snippet: SnippetSource<'a>,
}

/// Evaluates full search candidates with hybrid ranking fusion:
/// - Independent top-pinned items (`pin_order.is_some()`) always remain pinned at the top
///   in ascending `pin_order`.
/// - Field priority: alias > title/first-line > body > pinyin > OCR.
/// - Exact and prefix match boosts on alias, title, body, and pinyin.
/// - Frecency boost (`ln(paste_count + 1) * 0.5^(age_hours / 72)`).
/// - Gentle contextual boost when `ctx.active_app` matches source app or prior paste destinations.
pub fn filter_and_rank_candidates_with_context(
    candidates: Vec<SearchCandidate>,
    parsed: &ParsedQuery,
    ctx: SearchContext<'_>,
) -> Vec<ClipSummary> {
    let refs: Vec<&SearchCandidate> = candidates.iter().collect();
    filter_and_rank_candidate_refs_top_k(&refs, parsed, ctx, usize::MAX)
}

struct DirectPending<'a> {
    det_score: i64,
    cand: &'a SearchCandidate,
    snippet: SnippetSource<'a>,
}

struct QueryTerms<'a> {
    query_lower: &'a str,
    query_is_ascii: bool,
    q_tag: &'a str,
    q_tag_is_ascii: bool,
    tokens_lower: &'a [(&'a str, bool)],
}

struct DirectMatch<'a> {
    any_alias: bool,
    any_tag: bool,
    any_title: bool,
    any_preview: bool,
    any_deep: bool,
    any_derived: bool,
    any_pinyin: bool,
    any_ocr: bool,
    any_app: bool,
    deep_token: Option<&'a str>,
    derived_token: Option<&'a str>,
}

struct FuzzyScorer {
    pattern: Pattern,
    matcher: Matcher,
    haystack_buf: String,
    utf32_buf: Vec<char>,
}

impl FuzzyScorer {
    fn load(&mut self, cand: &SearchCandidate) {
        write_fuzzy_haystack_into(cand, &mut self.haystack_buf);
    }

    fn haystack(&self) -> &str {
        &self.haystack_buf
    }

    fn score(&mut self) -> Option<i64> {
        self.pattern
            .score(
                Utf32Str::new(&self.haystack_buf, &mut self.utf32_buf),
                &mut self.matcher,
            )
            .map(i64::from)
    }
}

struct FuzzyFallbackParams<'a> {
    active_app_lower: Option<&'a str>,
    active_app_ascii: bool,
    now_ms: i64,
    min_fuzzy_only_score: i64,
    max_non_direct_total: i64,
    can_ascii_subseq_prefilter: bool,
    tokens_lower: &'a [(&'a str, bool)],
}

/// Zero-copy borrowed Top-K search ranker avoiding intermediate `SearchCandidate` clones,
/// per-row `.to_lowercase()` allocations, `format!` haystack allocations, and `serde_json`
/// `HashMap` allocations in the hot scoring loop.
///
/// Only the winning `<= limit` summaries are cloned and hydrated with `match_snippet`.
pub fn filter_and_rank_candidate_refs_top_k(
    candidates: &[&SearchCandidate],
    parsed: &ParsedQuery,
    ctx: SearchContext<'_>,
    limit: usize,
) -> Vec<ClipSummary> {
    rank_candidate_refs_top_k(candidates, parsed, ctx, limit)
        .into_iter()
        .map(|entry| entry.summary)
        .collect()
}

pub(crate) struct RankedSummary {
    score: i64,
    pub(crate) summary: ClipSummary,
}

pub(crate) fn compare_ranked_summaries(a: &RankedSummary, b: &RankedSummary) -> std::cmp::Ordering {
    compare_search_rank(&a.summary, a.score, &b.summary, b.score)
}

fn compare_search_rank(
    a: &ClipSummary,
    a_score: i64,
    b: &ClipSummary,
    b_score: i64,
) -> std::cmp::Ordering {
    compare_pin_order(a, b)
        .then_with(|| b_score.cmp(&a_score))
        .then_with(|| b.updated_at_ms.cmp(&a.updated_at_ms))
        .then_with(|| b.id.0.cmp(&a.id.0))
}

pub(crate) fn rank_candidate_refs_top_k(
    candidates: &[&SearchCandidate],
    parsed: &ParsedQuery,
    ctx: SearchContext<'_>,
    limit: usize,
) -> Vec<RankedSummary> {
    if limit == 0 || candidates.is_empty() {
        return Vec::new();
    }

    let mut scratch = String::with_capacity(256);
    let mut filtered = filter_candidates(candidates, parsed, &mut scratch);
    if filtered.is_empty() {
        return Vec::new();
    }

    if parsed.free_text.is_empty() {
        let cmp = |a: &(&SearchCandidate, SnippetSource<'_>),
                   b: &(&SearchCandidate, SnippetSource<'_>)| {
            compare_search_rank(&a.0.summary, 0, &b.0.summary, 0)
        };
        if filtered.len() > limit {
            filtered.select_nth_unstable_by(limit, cmp);
            filtered.truncate(limit);
        }
        filtered.sort_unstable_by(cmp);
        return filtered
            .into_iter()
            .map(|(cand, snippet)| RankedSummary {
                score: 0,
                summary: materialize_summary(cand, snippet),
            })
            .collect();
    }

    let query_lower = parsed.free_text.trim().to_lowercase();
    let query_is_ascii = query_lower.is_ascii();
    let q_tag = query_lower.trim_start_matches('#');
    let q_tag_is_ascii = q_tag.is_ascii();
    let tokens_lower: Vec<(&str, bool)> = query_lower
        .split_whitespace()
        .filter(|t| !t.is_empty())
        .map(|t| (t, t.is_ascii()))
        .collect();
    let terms = QueryTerms {
        query_lower: &query_lower,
        query_is_ascii,
        q_tag,
        q_tag_is_ascii,
        tokens_lower: &tokens_lower,
    };
    let active_app_lower = ctx
        .active_app
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase);
    let active_app_ascii = active_app_lower.as_deref().is_some_and(str::is_ascii);

    let mut matcher = Matcher::new(Config::DEFAULT);
    let pattern = Pattern::new(
        &parsed.free_text,
        CaseMatching::Ignore,
        Normalization::Smart,
        AtomKind::Fuzzy,
    );
    let min_fuzzy_only_score = (parsed.free_text.chars().count() as i64 * 18).max(32);
    // Compute a tight, mathematically sound upper bound on `nucleo` Pattern::score for this
    // exact query by scoring a synthetic perfect word-boundary self-match (" <query>").
    let mut utf32_buf = Vec::new();
    let mut perfect_probe = String::with_capacity(parsed.free_text.len() + 2);
    perfect_probe.push(' ');
    perfect_probe.push_str(&parsed.free_text);
    let self_perfect_score = pattern
        .score(Utf32Str::new(&perfect_probe, &mut utf32_buf), &mut matcher)
        .map(i64::from)
        .unwrap_or(128);
    // Add generous safety margin (+64) covering case-exact / delimiter bonus edge cases.
    let max_fuzzy_upper = self_perfect_score.saturating_add(64);

    let mut direct_pending: Vec<DirectPending<'_>> = Vec::with_capacity(filtered.len().min(256));
    let mut fuzzy_fallback: Vec<&SearchCandidate> = Vec::new();
    let mut pinned_direct_count = 0usize;

    for (cand, _) in filtered {
        let Some(matched) = match_direct_tokens(cand, terms.tokens_lower, &mut scratch) else {
            fuzzy_fallback.push(cand);
            continue;
        };
        let (det, snippet) = score_direct_fields(cand, &terms, &matched, &mut scratch);
        let app_raw = cand.summary.source_app_name.as_deref().unwrap_or("");
        let frecency_boost = compute_frecency_boost(
            cand.paste_count,
            cand.summary.use_count,
            cand.last_pasted_at_ms.unwrap_or(cand.summary.updated_at_ms),
            ctx.now_ms,
        );
        let app_context_boost = compute_active_app_boost_fast(
            active_app_lower.as_deref(),
            active_app_ascii,
            app_raw,
            &cand.paste_apps_json,
            &mut scratch,
        );
        if cand.summary.pin_order.is_some() {
            pinned_direct_count += 1;
        }
        direct_pending.push(DirectPending {
            det_score: det + frecency_boost + app_context_boost,
            cand,
            snippet,
        });
    }

    // Exact branch-and-bound Top-K threshold: compute the K-th highest deterministic lower bound
    // among non-pinned direct matches so rows whose `det_score + max_fuzzy_upper` falls strictly
    // below the threshold skip `nucleo` DP with mathematically identical Top-K results.
    let prune_cutoff = compute_prune_cutoff(&direct_pending, limit, pinned_direct_count);

    let mut scorer = FuzzyScorer {
        pattern,
        matcher,
        haystack_buf: String::with_capacity(512),
        utf32_buf,
    };
    let mut scored: Vec<ScoredCandidateRef<'_>> =
        Vec::with_capacity(direct_pending.len().min(limit.saturating_mul(2).max(64)));

    score_direct_pending(
        direct_pending,
        prune_cutoff,
        max_fuzzy_upper,
        &mut scorer,
        &mut scored,
    );

    // Non-direct fuzzy fallback rows can only beat `prune_cutoff` if pinned or if their maximum
    // possible fuzzy + frecency + app boost reaches `prune_cutoff`.
    // Frecency can reach 180*ln(u32::MAX+1) and app-context boost up to 55+180; the previous
    // fixed +1200 bound undercounted high paste_count candidates and pruned valid Top-K hits.
    let max_frecency_upper = ((f64::from(u32::MAX) + 1.0).ln() * 180.0).ceil() as i64;
    let max_non_direct_total = max_fuzzy_upper
        .saturating_add(max_frecency_upper)
        .saturating_add(235);
    let can_ascii_subseq_prefilter = query_is_ascii
        && !parsed.free_text.contains('|')
        && !parsed.free_text.contains('!')
        && !parsed.free_text.contains('\\');
    let fallback_params = FuzzyFallbackParams {
        active_app_lower: active_app_lower.as_deref(),
        active_app_ascii,
        now_ms: ctx.now_ms,
        min_fuzzy_only_score,
        max_non_direct_total,
        can_ascii_subseq_prefilter,
        tokens_lower: &tokens_lower,
    };
    score_fuzzy_fallbacks(
        fuzzy_fallback,
        prune_cutoff,
        &fallback_params,
        &mut scorer,
        &mut scratch,
        &mut scored,
    );

    let cmp = |a: &ScoredCandidateRef<'_>, b: &ScoredCandidateRef<'_>| {
        compare_search_rank(&a.cand.summary, a.score, &b.cand.summary, b.score)
    };

    if scored.len() > limit {
        scored.select_nth_unstable_by(limit, cmp);
        scored.truncate(limit);
    }
    scored.sort_unstable_by(cmp);

    scored
        .into_iter()
        .map(|entry| RankedSummary {
            score: entry.score,
            summary: materialize_summary(entry.cand, entry.snippet),
        })
        .collect()
}

fn filter_candidates<'a>(
    candidates: &[&'a SearchCandidate],
    parsed: &ParsedQuery,
    scratch: &mut String,
) -> Vec<(&'a SearchCandidate, SnippetSource<'a>)> {
    let regex = parsed.regex_pattern.as_deref().and_then(compile_safe_regex);
    if parsed.regex_pattern.is_some() && regex.is_none() {
        return Vec::new();
    }

    let app_filter_lower = parsed.app_filter.as_deref();
    let app_filter_ascii = app_filter_lower.is_some_and(str::is_ascii);
    let mut filtered: Vec<(&SearchCandidate, SnippetSource<'_>)> =
        Vec::with_capacity(candidates.len().min(256));

    for &cand in candidates {
        if let Some(tab) = parsed.type_filter
            && !matches_filter_tab(&cand.summary, tab)
        {
            continue;
        }
        if let Some(app_sub) = app_filter_lower {
            let matches_app = cand
                .summary
                .source_app_name
                .as_deref()
                .is_some_and(|name| contains_ci(name, app_sub, app_filter_ascii, scratch));
            if !matches_app {
                continue;
            }
        }
        if !parsed.tag_filters.is_empty()
            && !tags_match_filter_groups(&cand.summary.tags, &parsed.tag_filters)
        {
            continue;
        }
        if let Some(re) = &regex {
            if re.is_match(&cand.summary.alias)
                || re.is_match(&cand.summary.preview_text)
                || re.is_match(&cand.summary.ocr_text)
            {
                filtered.push((cand, SnippetSource::None));
                continue;
            }
            if let Some(mat) = re.find(&cand.search_text) {
                filtered.push((cand, SnippetSource::RegexSearch(mat.start(), mat.end())));
                continue;
            }
            if let Some(derived) = cand.summary.derived_text.as_deref()
                && let Some(mat) = re.find(derived)
            {
                filtered.push((cand, SnippetSource::RegexDerived(mat.start(), mat.end())));
                continue;
            }
            continue;
        }
        filtered.push((cand, SnippetSource::None));
    }
    filtered
}

fn match_direct_tokens<'a>(
    cand: &SearchCandidate,
    tokens_lower: &[(&'a str, bool)],
    scratch: &mut String,
) -> Option<DirectMatch<'a>> {
    let alias_raw = cand.summary.alias.trim();
    let preview_raw = cand.summary.preview_text.as_str();
    let full_raw = cand.search_text.as_str();
    let title_raw = extract_title_line(full_raw, preview_raw);
    let title_eq_preview = title_raw == preview_raw;
    let full_eq_preview = full_raw.len() == preview_raw.len() && full_raw == preview_raw;
    let derived_raw = cand.summary.derived_text.as_deref().unwrap_or("");
    let pinyin_raw = cand.pinyin_index.as_str();
    let ocr_raw = cand.summary.ocr_text.as_str();
    let app_raw = cand.summary.source_app_name.as_deref().unwrap_or("");

    let mut any_alias = false;
    let mut any_tag = false;
    let mut any_title = false;
    let mut any_preview = false;
    let mut any_deep = false;
    let mut any_derived = false;
    let mut any_pinyin = false;
    let mut any_ocr = false;
    let mut any_app = false;
    let mut deep_token: Option<&str> = None;
    let mut derived_token: Option<&str> = None;

    for &(tok, tok_ascii) in tokens_lower {
        let tag_tok = tok.trim_start_matches('#');
        let tag_ascii = tok_ascii;
        let hit_alias = !alias_raw.is_empty() && contains_ci(alias_raw, tok, tok_ascii, scratch);
        let hit_tag = !tag_tok.is_empty()
            && !cand.summary.tags.is_empty()
            && cand
                .summary
                .tags
                .iter()
                .any(|t| contains_ci(t, tag_tok, tag_ascii, scratch));
        let hit_preview = contains_ci(preview_raw, tok, tok_ascii, scratch);
        let hit_title = if title_eq_preview {
            hit_preview
        } else {
            !title_raw.is_empty() && contains_ci(title_raw, tok, tok_ascii, scratch)
        };
        let hit_full = if hit_preview || full_eq_preview {
            hit_preview
        } else {
            contains_ci(full_raw, tok, tok_ascii, scratch)
        };
        let hit_derived =
            !derived_raw.is_empty() && contains_ci(derived_raw, tok, tok_ascii, scratch);
        let hit_pinyin = !pinyin_raw.is_empty() && contains_ci(pinyin_raw, tok, tok_ascii, scratch);
        let hit_ocr = !ocr_raw.is_empty() && contains_ci(ocr_raw, tok, tok_ascii, scratch);
        let hit_app = !app_raw.is_empty() && contains_ci(app_raw, tok, tok_ascii, scratch);

        if !(hit_alias
            || hit_tag
            || hit_title
            || hit_preview
            || hit_full
            || hit_derived
            || hit_pinyin
            || hit_ocr
            || hit_app)
        {
            return None;
        }
        any_alias |= hit_alias;
        any_tag |= hit_tag;
        any_title |= hit_title;
        any_preview |= hit_preview;
        if hit_full && !hit_preview {
            any_deep = true;
            if deep_token.is_none() {
                deep_token = Some(tok);
            }
        }
        if hit_derived {
            any_derived = true;
            if !hit_preview && !hit_full && derived_token.is_none() {
                derived_token = Some(tok);
            }
        }
        any_pinyin |= hit_pinyin;
        any_ocr |= hit_ocr;
        any_app |= hit_app;
    }

    Some(DirectMatch {
        any_alias,
        any_tag,
        any_title,
        any_preview,
        any_deep,
        any_derived,
        any_pinyin,
        any_ocr,
        any_app,
        deep_token,
        derived_token,
    })
}

fn score_direct_fields<'a>(
    cand: &SearchCandidate,
    terms: &QueryTerms<'a>,
    matched: &DirectMatch<'a>,
    scratch: &mut String,
) -> (i64, SnippetSource<'a>) {
    let alias_raw = cand.summary.alias.trim();
    let preview_raw = cand.summary.preview_text.as_str();
    let full_raw = cand.search_text.as_str();
    let title_raw = extract_title_line(full_raw, preview_raw);
    let derived_raw = cand.summary.derived_text.as_deref().unwrap_or("");
    let pinyin_raw = cand.pinyin_index.as_str();
    let ocr_raw = cand.summary.ocr_text.as_str();

    let mut snippet = SnippetSource::None;
    let mut det = 0i64;
    // Field priority: alias > title > tags > body / derived_text > pinyin > OCR.
    if matched.any_alias {
        det += 2_800;
        det += exact_or_prefix_bonus_ci(
            alias_raw,
            terms.query_lower,
            terms.query_is_ascii,
            900,
            500,
            scratch,
        );
    }
    if matched.any_title {
        det += 1_500;
        det += exact_or_prefix_bonus_ci(
            title_raw,
            terms.query_lower,
            terms.query_is_ascii,
            500,
            320,
            scratch,
        );
    }
    if matched.any_tag {
        det += 1_250;
        if !terms.q_tag.is_empty()
            && cand
                .summary
                .tags
                .iter()
                .any(|t| eq_ci(t, terms.q_tag, terms.q_tag_is_ascii, scratch))
        {
            det += 400;
        }
    }
    if matched.any_preview {
        det += 900;
        det += exact_or_prefix_bonus_ci(
            preview_raw,
            terms.query_lower,
            terms.query_is_ascii,
            260,
            180,
            scratch,
        );
    } else if matched.any_deep {
        det += 720;
        if let Some(tok) = matched.deep_token {
            snippet = SnippetSource::DeepToken(tok);
        }
    }
    if matched.any_derived {
        det += 760;
        det += exact_or_prefix_bonus_ci(
            derived_raw,
            terms.query_lower,
            terms.query_is_ascii,
            220,
            150,
            scratch,
        );
        if !matched.any_preview
            && matches!(snippet, SnippetSource::None)
            && cand.summary.derived_text.is_some()
        {
            let snippet_tok = matched
                .derived_token
                .or_else(|| terms.tokens_lower.first().map(|(t, _)| *t))
                .unwrap_or("");
            if !snippet_tok.is_empty() {
                snippet = SnippetSource::DerivedToken(snippet_tok);
            }
        }
    }
    if matched.any_pinyin {
        det += 680;
        det += exact_or_prefix_bonus_ci(
            pinyin_raw,
            terms.query_lower,
            terms.query_is_ascii,
            200,
            140,
            scratch,
        );
    }
    if matched.any_ocr {
        det += 520;
        det += exact_or_prefix_bonus_ci(
            ocr_raw,
            terms.query_lower,
            terms.query_is_ascii,
            160,
            100,
            scratch,
        );
        if !matched.any_preview
            && matches!(snippet, SnippetSource::None)
            && let Some((tok, _)) = terms.tokens_lower.first()
        {
            snippet = SnippetSource::OcrToken(tok);
        }
    }
    if matched.any_app {
        det += 360;
    }
    (det, snippet)
}

fn compute_prune_cutoff(
    direct_pending: &[DirectPending<'_>],
    limit: usize,
    pinned_direct_count: usize,
) -> Option<i64> {
    let non_pinned_slots = limit.saturating_sub(pinned_direct_count);
    let non_pinned_direct_count = direct_pending.len().saturating_sub(pinned_direct_count);
    if limit < usize::MAX && non_pinned_slots > 0 && non_pinned_direct_count > non_pinned_slots {
        let mut non_pinned_scores: Vec<i64> = direct_pending
            .iter()
            .filter(|d| d.cand.summary.pin_order.is_none())
            .map(|d| d.det_score)
            .collect();
        let kth = non_pinned_slots - 1;
        let (_, pivot, _) = non_pinned_scores.select_nth_unstable_by(kth, |a, b| b.cmp(a));
        Some(*pivot)
    } else if limit < usize::MAX && non_pinned_slots == 0 {
        Some(i64::MAX / 2)
    } else {
        None
    }
}

fn score_direct_pending<'a>(
    direct_pending: Vec<DirectPending<'a>>,
    prune_cutoff: Option<i64>,
    max_fuzzy_upper: i64,
    scorer: &mut FuzzyScorer,
    scored: &mut Vec<ScoredCandidateRef<'a>>,
) {
    for item in direct_pending {
        let is_favorite = item.cand.summary.pin_order.is_some();
        if !is_favorite
            && let Some(cutoff) = prune_cutoff
            && item.det_score.saturating_add(max_fuzzy_upper) < cutoff
        {
            continue;
        }
        scorer.load(item.cand);
        let fuzzy_score = scorer.score().unwrap_or(80);
        scored.push(ScoredCandidateRef {
            score: item.det_score + fuzzy_score,
            cand: item.cand,
            snippet: item.snippet,
        });
    }
}

fn score_fuzzy_fallbacks<'a>(
    fallback: Vec<&'a SearchCandidate>,
    prune_cutoff: Option<i64>,
    params: &FuzzyFallbackParams<'a>,
    scorer: &mut FuzzyScorer,
    scratch: &mut String,
    scored: &mut Vec<ScoredCandidateRef<'a>>,
) {
    for cand in fallback {
        let is_favorite = cand.summary.pin_order.is_some();
        if !is_favorite
            && let Some(cutoff) = prune_cutoff
            && params.max_non_direct_total < cutoff
        {
            continue;
        }
        scorer.load(cand);
        if params.can_ascii_subseq_prefilter
            && scorer.haystack().is_ascii()
            && !all_tokens_ascii_subsequence_ci(scorer.haystack().as_bytes(), params.tokens_lower)
        {
            continue;
        }
        let Some(fs) = scorer.score() else {
            continue;
        };
        if fs < params.min_fuzzy_only_score {
            continue;
        }
        let app_raw = cand.summary.source_app_name.as_deref().unwrap_or("");
        let frecency_boost = compute_frecency_boost(
            cand.paste_count,
            cand.summary.use_count,
            cand.last_pasted_at_ms.unwrap_or(cand.summary.updated_at_ms),
            params.now_ms,
        );
        let app_context_boost = compute_active_app_boost_fast(
            params.active_app_lower,
            params.active_app_ascii,
            app_raw,
            &cand.paste_apps_json,
            scratch,
        );
        scored.push(ScoredCandidateRef {
            score: fs + frecency_boost + app_context_boost,
            cand,
            snippet: SnippetSource::None,
        });
    }
}

fn materialize_summary(cand: &SearchCandidate, snippet: SnippetSource<'_>) -> ClipSummary {
    let mut summary = cand.summary.clone();
    summary.match_snippet = match snippet {
        SnippetSource::None => None,
        SnippetSource::RegexSearch(start, end) => {
            Some(extract_byte_window_snippet(&cand.search_text, start, end))
        }
        SnippetSource::RegexDerived(start, end) => cand
            .summary
            .derived_text
            .as_deref()
            .map(|d| extract_byte_window_snippet(d, start, end)),
        SnippetSource::DeepToken(tok) => find_case_insensitive_snippet(&cand.search_text, tok),
        SnippetSource::DerivedToken(tok) => cand
            .summary
            .derived_text
            .as_deref()
            .and_then(|d| find_case_insensitive_snippet(d, tok)),
        SnippetSource::OcrToken(tok) => find_case_insensitive_snippet(&cand.summary.ocr_text, tok),
    };
    summary
}

/// Appends the fuzzy-searchable fields of `cand` into reusable `out`, avoiding per-row `format!`.
pub(crate) fn write_fuzzy_haystack_into(cand: &SearchCandidate, out: &mut String) {
    out.clear();
    let push_part = |buf: &mut String, part: &str| {
        if !part.is_empty() {
            if !buf.is_empty() {
                buf.push(' ');
            }
            buf.push_str(part);
        }
    };
    push_part(out, &cand.summary.alias);
    push_part(out, &cand.summary.preview_text);
    if let Some(dt) = cand.summary.derived_text.as_deref() {
        push_part(out, dt);
    }
    push_part(out, &cand.pinyin_index);
    push_part(out, &cand.summary.ocr_text);
    if let Some(app) = cand.summary.source_app_name.as_deref() {
        push_part(out, app);
    }
    for tag in &cand.summary.tags {
        push_part(out, tag);
    }
}

fn compare_pin_order(a: &ClipSummary, b: &ClipSummary) -> std::cmp::Ordering {
    a.pin_order
        .is_none()
        .cmp(&b.pin_order.is_none())
        .then_with(|| a.pin_order.cmp(&b.pin_order))
}

fn extract_title_line<'a>(search_text: &'a str, preview_text: &'a str) -> &'a str {
    search_text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_else(|| preview_text.trim())
}

fn compute_frecency_boost(
    paste_count: u32,
    use_count: u32,
    reference_ts_ms: i64,
    now_ms: i64,
) -> i64 {
    const HALF_LIFE_HOURS: f64 = 72.0;
    let age_hours = (now_ms.saturating_sub(reference_ts_ms).max(0) as f64) / 3_600_000.0;
    let decay = 0.5_f64.powf(age_hours / HALF_LIFE_HOURS);
    if paste_count > 0 {
        let freq = (f64::from(paste_count) + 1.0).ln();
        (freq * decay * 180.0).round() as i64
    } else if use_count > 1 {
        let freq = (f64::from(use_count)).ln();
        (freq * decay * 35.0).round().min(45.0) as i64
    } else {
        0
    }
}

fn find_case_insensitive_snippet(haystack: &str, needle_lower: &str) -> Option<String> {
    let first = find_first_case_insensitive_range(haystack, needle_lower)?;
    Some(extract_byte_window_snippet(
        haystack,
        first.start,
        first.end,
    ))
}

fn extract_byte_window_snippet(text: &str, match_start: usize, match_end: usize) -> String {
    let before = text[..match_start]
        .chars()
        .rev()
        .take(24)
        .collect::<Vec<_>>();
    let prefix_truncated = text[..match_start].chars().rev().nth(24).is_some();
    let prefix: String = before.into_iter().rev().collect();

    let matched = &text[match_start..match_end];
    let after: String = text[match_end..].chars().take(36).collect();
    let suffix_truncated = text[match_end..].chars().nth(36).is_some();

    let mut out = String::new();
    if prefix_truncated {
        out.push('…');
    }
    out.push_str(prefix.trim_start());
    out.push_str(matched);
    out.push_str(after.trim_end());
    if suffix_truncated {
        out.push('…');
    }
    out.replace(['\r', '\n'], " ")
}

/// Columnar filter predicate shared by [`matches_filter_tab`] and the SoA [`crate::hot_index::HotIndex`].
pub const fn columns_match_filter_tab(
    kind: ClipKind,
    subtype: SmartSubtype,
    is_favorite: bool,
    tab: FilterTab,
) -> bool {
    match tab {
        FilterTab::All | FilterTab::Accounts => true,
        FilterTab::Text => matches!(kind, ClipKind::Text | ClipKind::RichText),
        FilterTab::Image => matches!(kind, ClipKind::Image),
        FilterTab::Code => matches!(
            subtype,
            SmartSubtype::Code | SmartSubtype::Json | SmartSubtype::Jwt
        ),
        FilterTab::Color => matches!(subtype, SmartSubtype::Color),
        FilterTab::Files => matches!(kind, ClipKind::Files),
        FilterTab::Favorites => is_favorite,
    }
}

/// Returns whether a clipboard summary satisfies the category predicate of `tab`.
pub fn matches_filter_tab(item: &ClipSummary, tab: FilterTab) -> bool {
    columns_match_filter_tab(item.kind, item.subtype, item.is_favorite, tab)
}

#[cfg(test)]
#[path = "search_tests.rs"]
mod tests;
