//! The three B1 tools: `find`, `server_status`, `sync`. Each returns the
//! serialized response envelope (envelope.rs); the MCP layer wraps it in a
//! text content block.

use crate::continuation;
use crate::envelope::{Meta, fail, fail_with_data, ok};
#[cfg(test)]
use crate::feedback::not_sent;
use crate::feedback::{self, Feedback, Outcome, refusal, sent};
use crate::license;
use crate::paging::{page, paging_json};
use crate::router::{self, Effective, FindParams};
use crate::state::AppState;
use crate::workspace::Workspace;
use rmcp::model::JsonObject;
use scout_core::paths::{PathStyle, format_path, matches_path_prefix};
use scout_core::scan::{ScanStop, StopReason};
use scout_lexical::language::language_of;
use scout_lexical::{StrictCaps, StrictMatch, StrictMode, StrictOutcome};
use scout_structural::StructuralCaps;
use serde_json::{Value, json};
use std::collections::HashMap;
#[cfg(test)]
use std::time::Duration;
use std::time::Instant;

/// How much of the requested scope an exhaustive tier actually got through.
///
/// A scan cut by the time budget or the parse cap covers a *sorted prefix* of
/// the scope — every file after the cut is simply unsearched.
/// `exhaustive: false` says so, but only in the abstract: on a large workspace a
/// truncated scan looks exactly like an honest "this code does not exist" (the
/// MCP-ISSUES.md report read one as a broken index). Reporting where coverage
/// ended turns it into something a caller can act on.
struct Coverage {
    scanned: usize,
    /// The size of the scope the *caller* asked about, so the number means the same
    /// thing on every tier. For the syntax-aware tiers this can exceed `scanned`
    /// with no stop at all: files in a language with no shipped grammar are in
    /// scope but outside what the tier can read.
    in_scope: usize,
    /// Where and why the scan stopped early; `None` when the whole scope was
    /// walked. (A `partial` with no stop means individual files were skipped as
    /// unreadable or oversized, not that the scan was cut short.)
    stop: Option<ScanStop>,
}

impl Coverage {
    fn complete(&self) -> bool {
        self.stop.is_none() && self.scanned >= self.in_scope
    }

    /// The disclosure hint, or `None` when the scan covered its whole scope.
    fn hint(&self, budget_ms: u64) -> Option<String> {
        let Some(stop) = &self.stop else {
            // No stop, but files the caller asked about were never read: the only
            // way that happens is a syntax-aware tier with no grammar for them.
            if self.complete() {
                return None;
            }
            return Some(format!(
                "PARTIAL SCOPE: this tier read {} of {} in-scope files — the rest are in a \
                 language it has no shipped grammar for and were not examined at all. Use \
                 {{target: \"content\", match: \"word\"}} for an exhaustive search over every file.",
                self.scanned, self.in_scope
            ));
        };
        // Each limit has its own remedy; naming the wrong one sends the caller to a
        // setting that cannot make the scan complete.
        let (reason, consequence) = match stop.reason {
            StopReason::ParseCap => (
                "hit the parse cap".to_string(),
                "files after that point were never parsed, so a zero/low hit count here does NOT \
                 mean the code is absent. Narrow the scope (scope.pathPrefix, scope.globs, \
                 scope.languages), or restart with --parse-cap. Without a CLI override, you can raise limits.structural-parse-cap in \
                 .glider/scout/config.toml — raising the time budget will not help."
                    .to_string(),
            ),
            StopReason::Budget => (
                format!("ran out of its {}s budget", budget_ms.div_ceil(1000)),
                "everything sorting after that point was never searched, so a zero/low hit count \
                 here does NOT mean the code is absent. Narrow the scope (scope.pathPrefix, \
                 scope.globs, scope.languages) and re-run, or restart with --find-budget. Without a CLI override, you can raise limits.find-budget-ms in \
                 .glider/scout/config.toml."
                    .to_string(),
            ),
        };
        Some(format!(
            "INCOMPLETE SCAN: the search {reason} after {} of {} in-scope files, stopping at \
             '{}' — {consequence}",
            self.scanned, self.in_scope, stop.at
        ))
    }
}

/// Whether this leg returned every match the files it scanned produced.
///
/// A continuation token resumes *after* the scanned prefix, so anything that
/// prefix found and did not return is unreachable from then on: a caller
/// following the accumulate-the-legs guidance would never see it. A `take`
/// smaller than the leg's match count is the ordinary way that happens, and a
/// floored total means the count itself is a lower bound, so more may be there.
fn returned_all_it_found(paging: &Value) -> bool {
    paging["totalIsFloor"] != json!(true) && paging["total"] == paging["returned"]
}

/// The index state a continuation token is pinned to, read as one value.
fn current_stamp(state: &AppState) -> continuation::IndexStamp {
    continuation::IndexStamp {
        revision: state.gate.revision(),
        applied_batches: state.gate.applied_batches(),
        offered: state.gate.offered(),
    }
}

/// Distinguish page identities across server restarts as well as workspace loads.
static PAGE_SESSION: std::sync::LazyLock<uuid::Uuid> = std::sync::LazyLock::new(uuid::Uuid::new_v4);

fn page_identity(
    generation: u64,
    stamp: continuation::IndexStamp,
    route: &str,
    ranking_identity: Option<&str>,
) -> String {
    format!(
        "{}:{generation}:{}:{}:{}:{route}:{}",
        *PAGE_SESSION,
        stamp.revision,
        stamp.applied_batches,
        stamp.offered,
        ranking_identity.unwrap_or("lexical")
    )
}

/// A stable name for the tier that actually ran, for the continuation identity.
fn effective_route_name(effective: &Effective) -> &'static str {
    match effective {
        Effective::FuzzyFiles => "fuzzyFiles",
        Effective::FuzzyContent => "fuzzyContent",
        Effective::FuzzyIdentifiers => "fuzzyIdentifiers",
        Effective::SymbolOutline => "symbolOutline",
        Effective::StrictContent(_) => "strictContent",
        Effective::StrictPaths(_) => "strictPaths",
        Effective::Semantic => "semantic",
        // Any structural shape; the discriminant is enough to tell routes apart.
        _ => "structural",
    }
}

fn arg<'a>(args: &'a Option<JsonObject>, key: &str) -> Option<&'a Value> {
    args.as_ref().and_then(|a| a.get(key))
}

fn str_arg(args: &Option<JsonObject>, key: &str, default: &str) -> Result<String, String> {
    match arg(args, key) {
        None => Ok(default.to_string()),
        Some(Value::String(s)) => Ok(s.clone()),
        Some(other) => Err(format!("'{key}' must be a string, got {other}")),
    }
}

/// The values `find` accepts for each enum parameter, in the order the schema
/// lists them.
///
/// These mirror the `enum` arrays `schemas.rs` advertises to every MCP client,
/// and [`the_accepted_values_match_the_advertised_schema`] fails if the two ever
/// disagree. The schema literal stays hand-authored there — that file's contract
/// is to match the design doc byte for byte — so a test is what keeps the two
/// copies honest rather than a shared constant.
// `pub(crate)` for the telemetry lockstep guard: `enum_arg` below rejects
// anything outside these, so they are exactly what `find_route` can report as
// the *requested* target and match, and the ingest worker must list the same.
pub(crate) const TARGETS: &[&str] = &[
    "auto",
    "files",
    "content",
    "symbols",
    "structural",
    "semantic",
];
pub(crate) const MATCH_MODES: &[&str] = &["auto", "fuzzy", "literal", "regex", "word"];
/// The categories `send_feedback` accepts, in the order the schema lists them. One source with
/// the validator, so the tool and the worker cannot drift; the schema literal is checked against
/// it by [`the_accepted_values_match_the_advertised_schema`].
const FEEDBACK_CATEGORIES: &[&str] = crate::feedback::validate::CATEGORIES;
const CASES: &[&str] = &["auto", "sensitive", "insensitive"];
const PATH_STYLES: &[&str] = &["relative", "absolute"];

/// A string argument restricted to the values the schema advertises.
///
/// Until this existed the server advertised an `enum` and then accepted
/// anything: an unrecognised value fell through the router's catch-all arm and
/// was read as `auto`. A caller asking for `target: "text"` — a reasonable guess
/// at what `content` is called — got a ranked, top-N semantic search where it had
/// asked for an exhaustive literal one, and nothing in the response said so.
/// `data.route` did echo the resolved route, but only a caller who diffed that
/// echo against their own request could tell.
///
/// Silent coercion is the one failure the routing design cannot surface, which
/// is why this rejects rather than guesses.
///
/// Matching folds case and returns the canonical lowercase form. That keeps
/// `pathStyle: "Absolute"` working exactly as it did — of these four it was the
/// only one the server already folded — and makes `target: "Files"` route to
/// files instead of silently to `auto`.
fn enum_arg(
    args: &Option<JsonObject>,
    key: &str,
    allowed: &[&str],
    default: &str,
) -> Result<String, String> {
    let raw = str_arg(args, key, default)?;
    match allowed.iter().find(|a| a.eq_ignore_ascii_case(&raw)) {
        Some(canonical) => Ok((*canonical).to_string()),
        None => Err(format!(
            "'{key}' must be one of {}; got '{raw}'",
            allowed.join(", ")
        )),
    }
}

/// An optional string argument. Absent, null, or empty is `None`: the wire schema treats an empty
/// optional exactly as an omitted one.
fn opt_str_arg(args: &Option<JsonObject>, key: &str) -> Result<Option<String>, String> {
    match arg(args, key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.is_empty() => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(other) => Err(format!("'{key}' must be a string, got {other}")),
    }
}

/// A string-array argument, checked element by element.
///
/// `find`'s `str_vec` filters non-strings out silently, which is right for a glob list and wrong
/// here: a dropped element is a server name the report claims it carried and did not. The count
/// cap and the per-name pattern stay in `feedback::validate`, so this client and the worker
/// refuse identically.
fn str_array_arg(args: &Option<JsonObject>, key: &str) -> Result<Vec<String>, String> {
    match arg(args, key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for (i, item) in items.iter().enumerate() {
                match item {
                    Value::String(s) => out.push(s.clone()),
                    other => {
                        return Err(format!("'{key}[{i}]' must be a string, got {other}"));
                    }
                }
            }
            Ok(out)
        }
        Some(other) => Err(format!("'{key}' must be an array of strings, got {other}")),
    }
}

fn usize_arg(args: &Option<JsonObject>, key: &str, default: usize) -> Result<usize, String> {
    match arg(args, key) {
        None => Ok(default),
        Some(v) => v
            .as_u64()
            .map(|n| n as usize)
            .ok_or_else(|| format!("'{key}' must be a non-negative integer, got {v}")),
    }
}

pub(crate) fn parse_find_params(args: &Option<JsonObject>) -> Result<FindParams, String> {
    let query = match arg(args, "query") {
        Some(Value::String(s)) if !s.trim().is_empty() => s.clone(),
        Some(Value::String(_)) => return Err("'query' must not be empty".into()),
        _ => return Err("'query' is required".into()),
    };
    let scope = arg(args, "scope").cloned().unwrap_or(Value::Null);
    let str_vec = |v: Option<&Value>| -> Vec<String> {
        v.and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    };
    Ok(FindParams {
        query,
        target: enum_arg(args, "target", TARGETS, "auto")?,
        match_mode: enum_arg(args, "match", MATCH_MODES, "auto")?,
        case: enum_arg(args, "case", CASES, "auto")?,
        path_prefix: scope
            .get("pathPrefix")
            .and_then(Value::as_str)
            .map(str::to_string),
        globs: str_vec(scope.get("globs")),
        languages: str_vec(scope.get("languages")),
        skip: usize_arg(args, "skip", 0)?,
        take: usize_arg(args, "take", 50)?.max(1),
        max_preview_chars: usize_arg(args, "maxPreviewChars", 200)?.max(16),
        path_style_absolute: enum_arg(args, "pathStyle", PATH_STYLES, "relative")? == "absolute",
        continuation_token: match arg(args, "continuationToken") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if s.trim().is_empty() => None,
            Some(Value::String(s)) => Some(s.clone()),
            Some(other) => {
                return Err(format!("'continuationToken' must be a string, got {other}"));
            }
        },
    })
}

pub(crate) struct ScopeFilter {
    excluded_prefixes: Vec<String>,
    prefix: Option<String>,
    include: Option<globset::GlobSet>,
    exclude: Option<globset::GlobSet>,
    languages: Vec<String>,
}

impl ScopeFilter {
    pub(crate) fn build(params: &FindParams) -> Result<ScopeFilter, String> {
        let mut include = globset::GlobSetBuilder::new();
        let mut exclude = globset::GlobSetBuilder::new();
        let (mut n_inc, mut n_exc) = (0usize, 0usize);
        for g in &params.globs {
            let (builder, pattern, n) = match g.strip_prefix('!') {
                Some(rest) => (&mut exclude, rest, &mut n_exc),
                None => (&mut include, g.as_str(), &mut n_inc),
            };
            // Inputs accept `/` or `\`; workspace paths are forward-slash, so
            // normalize the pattern (backslash is glob-escape otherwise).
            let normalized = scout_core::paths::normalize_slashes(pattern);
            let glob = globset::GlobBuilder::new(&normalized)
                .literal_separator(false)
                .build()
                .map_err(|e| format!("invalid glob '{g}': {e}"))?;
            builder.add(glob);
            *n += 1;
        }
        Ok(ScopeFilter {
            excluded_prefixes: Vec::new(),
            prefix: params.path_prefix.clone(),
            include: (n_inc > 0)
                .then(|| include.build())
                .transpose()
                .map_err(|e| e.to_string())?,
            exclude: (n_exc > 0)
                .then(|| exclude.build())
                .transpose()
                .map_err(|e| e.to_string())?,
            languages: params.languages.clone(),
        })
    }

    /// Whether any filter is set (fuzzy fetch widens its pool when so).
    fn is_active(&self) -> bool {
        self.prefix.is_some()
            || self.include.is_some()
            || self.exclude.is_some()
            || !self.languages.is_empty()
    }

    pub(crate) fn keeps(&self, rel: &str) -> bool {
        if self
            .excluded_prefixes
            .iter()
            .any(|prefix| matches_path_prefix(rel, prefix))
        {
            return false;
        }
        if let Some(prefix) = &self.prefix
            && !matches_path_prefix(rel, prefix)
        {
            return false;
        }
        if let Some(inc) = &self.include
            && !inc.is_match(rel)
        {
            return false;
        }
        if let Some(exc) = &self.exclude
            && exc.is_match(rel)
        {
            return false;
        }
        if !self.languages.is_empty() {
            let lang = language_of(rel);
            if !lang.is_some_and(|l| {
                self.languages
                    .iter()
                    .any(|want| want.eq_ignore_ascii_case(l))
            }) {
                return false;
            }
        }
        true
    }
}

fn fmt(state: &AppState, rel: &str, absolute: bool) -> String {
    let style = if absolute {
        PathStyle::Absolute
    } else {
        PathStyle::Relative
    };
    format_path(&state.paths.root, rel, style)
}

/// Cap a preview to `max_chars` characters (char-boundary safe). The semantic
/// tier stores a bounded snippet already; this clamps it to the request's
/// `maxPreviewChars` like the strict/structural backends do internally.
fn cap_preview(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    s.chars().take(max_chars).collect()
}

fn strict_item(state: &AppState, m: &StrictMatch, absolute: bool) -> Value {
    json!({
        "path": fmt(state, &m.path, absolute),
        "line": m.line,
        "column": m.column,
        "endLine": m.end_line,
        "endColumn": m.end_column,
        "preview": m.preview,
        "matchSpans": m.spans,
        "language": language_of(&m.path),
    })
}

/// Collect a fixed candidate horizon before ranking or selecting a page.
/// Returns (scoped hits, index_partial, pool_capped).
fn scoped_fuzzy_files(
    state: &AppState,
    pattern: &str,
    scope: &ScopeFilter,
    fuzzy_pool: usize,
    fetch_cap: usize,
    deadline: Option<Instant>,
) -> (Vec<scout_lexical::FuzzyFileHit>, bool, bool) {
    let mut collected = Vec::new();
    let mut index_partial = false;
    let mut offset = 0usize;
    loop {
        if offset >= fetch_cap || deadline.is_some_and(|end| Instant::now() >= end) {
            sort_by_score(&mut collected);
            return (collected, index_partial, true);
        }
        let readiness = deadline.map_or(std::time::Duration::from_secs(5), |end| {
            end.saturating_duration_since(Instant::now())
        });
        let page = state.engine.fuzzy_files_with_budget(
            pattern,
            offset,
            fuzzy_pool.min(fetch_cap - offset),
            readiness,
        );
        index_partial |= page.index_partial;
        collected.extend(page.hits.into_iter().filter(|h| scope.keeps(&h.path)));
        match page.next_offset {
            Some(next) if next < fetch_cap => offset = next,
            Some(_) => {
                sort_by_score(&mut collected);
                return (collected, index_partial, true); // The fixed candidate horizon ended.
            }
            None => {
                sort_by_score(&mut collected);
                return (collected, index_partial, false); // index exhausted
            }
        }
    }
}

/// Order hits collected across several fuzzy pages by score, highest first.
///
/// Each page is scored and ordered on its own, so concatenating pages can put a
/// high-scoring hit from the second page behind lower-scoring hits from the
/// first. That is visible whenever an initialism bonus lands on a later page.
/// Stable, so hits of equal score keep the order fff gave them.
fn sort_by_score(hits: &mut [scout_lexical::FuzzyFileHit]) {
    hits.sort_by_key(|hit| std::cmp::Reverse(hit.score));
}

/// Same paging discipline for fff fuzzy content hits.
fn scoped_fuzzy_content(
    state: &AppState,
    pattern: &str,
    scope: &ScopeFilter,
    fuzzy_pool: usize,
    fetch_cap: usize,
    budget_ms: u64,
) -> (Vec<scout_lexical::FuzzyContentHit>, bool, bool) {
    collect_fuzzy_content_pages(
        scope,
        fuzzy_pool,
        fetch_cap,
        budget_ms,
        |offset, limit, remaining| {
            state
                .engine
                .fuzzy_content(pattern, offset, limit, remaining)
        },
    )
}

fn collect_fuzzy_content_pages(
    scope: &ScopeFilter,
    fuzzy_pool: usize,
    fetch_cap: usize,
    budget_ms: u64,
    mut fetch: impl FnMut(usize, usize, u64) -> scout_lexical::FuzzyPage<scout_lexical::FuzzyContentHit>,
) -> (Vec<scout_lexical::FuzzyContentHit>, bool, bool) {
    let deadline = crate::cli_limits::deadline(budget_ms);
    let mut collected = Vec::new();
    let mut index_partial = false;
    let mut offset = 0usize;
    loop {
        let remaining = deadline.map_or(0, |end| {
            end.saturating_duration_since(Instant::now()).as_millis() as u64
        });
        if offset >= fetch_cap || (deadline.is_some() && remaining == 0) {
            // The saved ranking is bounded by time as well as candidate count.
            return (collected, index_partial, true);
        }
        let page = fetch(offset, fuzzy_pool.min(fetch_cap - offset), remaining);
        index_partial |= page.index_partial;
        collected.extend(page.hits.into_iter().filter(|h| scope.keeps(&h.path)));
        match page.next_offset {
            Some(next) if next < fetch_cap && next > offset && !index_partial => offset = next,
            Some(_) => return (collected, index_partial, true),
            None => return (collected, index_partial, false),
        }
    }
}

fn snapshot_window(
    ranked: Vec<Value>,
    skip: usize,
    take: usize,
    snapshot: &mut Option<Vec<Value>>,
) -> (Vec<Value>, usize) {
    // Independent watcher updates can expose a source location in two backend pools.
    // Keep its highest-ranked occurrence before saving the immutable candidate set.
    let mut seen = std::collections::HashSet::new();
    let ranked: Vec<_> = ranked
        .into_iter()
        .filter(|m| seen.insert((m["path"].clone(), m["line"].clone(), m["column"].clone())))
        .collect();
    let total = ranked.len();
    let window = ranked.iter().skip(skip).take(take).cloned().collect();
    *snapshot = Some(ranked);
    (window, total)
}

pub(crate) struct FindControl<'a> {
    pub policy: &'a scout_core::config::ScoutConfig,
    pub generation: u64,
    pub deadline: Option<Instant>,
    pub excluded_prefixes: Vec<String>,
    pub parse_cap: usize,
    pub candidate_cap: usize,
    pub start_at: Option<String>,
}

#[cfg(test)]
pub fn find(state: &AppState, args: Option<JsonObject>) -> String {
    find_controlled(state, args, None)
}

pub(crate) fn find_at_generation(
    state: &AppState,
    args: Option<JsonObject>,
    generation: u64,
) -> String {
    find_inner(state, args, None, generation)
}

pub(crate) fn find_controlled(
    state: &AppState,
    args: Option<JsonObject>,
    control: Option<&FindControl<'_>>,
) -> String {
    find_inner(
        state,
        args,
        control,
        control.map_or(state.generation, |control| control.generation),
    )
}

fn find_inner(
    state: &AppState,
    args: Option<JsonObject>,
    control: Option<&FindControl<'_>>,
    generation: u64,
) -> String {
    let config = control.map_or(&state.config, |control| control.policy);
    let mut meta = Meta::new(state.gate.revision(), generation);
    let params = match parse_find_params(&args) {
        Ok(p) => p,
        Err(e) => return fail(&e, &meta),
    };
    let snapshot_key = json!([
        state.session,
        generation,
        params.query,
        params.target,
        params.match_mode,
        params.case,
        params.path_prefix,
        params.globs,
        params.languages,
        params.max_preview_chars,
        params.path_style_absolute
    ])
    .to_string();
    if let Some(token) = params
        .continuation_token
        .as_deref()
        .filter(|t| crate::fuzzy_snapshot::is_token(t))
    {
        if params.skip > 0 {
            return fail(
                "A fuzzy continuationToken cannot be combined with skip. Remove skip to continue the snapshot.",
                &meta,
            );
        }
        return match state.fuzzy_snapshots.resume(
            token,
            &snapshot_key,
            params.take.min(config.limits.take_max),
        ) {
            Ok(mut page) => {
                page["meta"]["durationMs"] = json!(meta.started.elapsed().as_millis() as u64);
                let route = &page["data"]["route"];
                if control.is_none() {
                    state
                        .telemetry
                        .record_find_route(crate::telemetry::FindRoute {
                            target: &params.target,
                            resolved_target: route["target"].as_str().unwrap_or("content"),
                            match_mode: router::resolve(&params, false)
                                .requested_match
                                .unwrap_or("auto"),
                            resolved_match: route["match"].as_str().unwrap_or("fuzzy"),
                            tier: route["tier"].as_str().unwrap_or("lexical"),
                            degraded: !page["meta"]["degraded"].is_null(),
                            exhaustive: false,
                            partial: page["meta"]["partial"] == true,
                            has_matches: page["data"]["matches"]
                                .as_array()
                                .is_some_and(|m| !m.is_empty()),
                            duration: meta.started.elapsed(),
                        });
                }
                page.to_string()
            }
            Err(error) => fail(error, &meta),
        };
    }
    let mut scope = match ScopeFilter::build(&params) {
        Ok(s) => s,
        Err(e) => return fail(&e, &meta),
    };

    if let Some(control) = control {
        scope.excluded_prefixes = control.excluded_prefixes.clone();
    }

    // One snapshot of the tier for the whole request, so routing and answering
    // cannot disagree if provisioning finishes mid-request.
    // `ready`, not `get`: a still-warming index would answer by omission.
    let mut semantic = if control.is_none() {
        state.semantic.ready()
    } else {
        None
    };
    // Route before flushing: the plan decides whether the freshness gate has to
    // run the (slow) embedder at all, so a non-semantic route never pays for it.
    let mut plan = router::resolve(&params, semantic.is_some());
    let mut semantic_route = matches!(plan.effective, Effective::Semantic);

    // Freshness gate: apply pending changes, answer at that revision.
    meta.index_revision = if let Some(control) = control {
        match state.flush_lexical_deadline(control.deadline) {
            Ok(revision) => revision,
            Err(error) => return fail(&error, &meta),
        }
    } else {
        state.flush_before_read(semantic_route)
    };

    // #533 idle-eviction race: an eviction tick can `take` the snapshotted engine
    // between the `ready()` above and this flush — which then dropped its semantic
    // freshness batch, because an evicted slot is disabled. The snapshot is a hint;
    // the slot is the truth. If it is no longer the installed, serving engine, do
    // not answer semantic from a stale snapshot: re-resolve without it, so this query
    // degrades to lexical (and re-warms, below) exactly as an unavailable tier does.
    // The common path is one RwLock read that confirms the snapshot and moves on.
    if semantic_route {
        let still_serving = match (state.semantic.ready(), semantic.as_ref()) {
            (Some(current), Some(snapshot)) => std::sync::Arc::ptr_eq(&current, snapshot),
            _ => false,
        };
        if !still_serving {
            semantic = None;
            plan = router::resolve(&params, false);
            semantic_route = false;
        }
    }

    let take_max = if control.is_some() {
        params.take
    } else {
        config.limits.take_max
    };
    let mut hints: Vec<String> = Vec::new();
    // A semantic answer with no explicit `take` pages at the configured semantic
    // top-k — that is what the setting is for; every other route keeps the
    // schema default.
    let take_explicit = args.as_ref().is_some_and(|a| a.contains_key("take"));
    let requested_take = if semantic_route && !take_explicit {
        state.config.semantic.top_k
    } else {
        params.take
    };
    let take = if requested_take > take_max {
        hints.push(format!(
            "take clamped to the configured maximum of {take_max}"
        ));
        take_max
    } else {
        requested_take
    };

    meta.degraded = plan.degraded.clone();
    // One status snapshot drives both the degrade text and the structured
    // meta.semantic below, so a Warming→Ready flip mid-request can never leave the
    // two disagreeing (a "building" reason beside a "ready" state).
    let semantic_status = state.semantic.status();
    // The router only knows *that* the tier was unavailable; the slot knows why
    // (downloading, loading, still warming, load failed). Name the real step, so
    // "wait and retry" is distinguishable from "it is misconfigured".
    if let Some(reason) = semantic_status.reason().filter(|_| plan.degraded_semantic) {
        meta.degraded = Some(format!(
            "semantic tier unavailable: {reason}; answered lexically"
        ));
    }
    // #533: when the caller asked for semantic — whether it was served or degraded
    // to lexical — put the structured tier state inline, so an agent can decide
    // from the response whether to wait on the build or take the lexical answer.
    if semantic_route || plan.degraded_semantic {
        let progress = state.semantic.get().map(|e| e.progress());
        meta.semantic = Some(crate::state::semantic_meta(&semantic_status, progress));
    }
    // #533 idle eviction: any semantic-intent query is activity that resets the idle
    // timer; one that finds the tier evicted also asks the warmer to re-warm it from
    // disk. Intent = a served semantic route, an explicit target:semantic that
    // degraded, or an `auto` natural-language query that would have routed semantic —
    // so the default NL path re-warms an idle tier instead of degrading permanently.
    // Re-warm is async; this query still answers lexically.
    if semantic_route || plan.degraded_semantic || plan.wanted_semantic {
        if matches!(semantic_status, crate::state::SemanticStatus::Idle) {
            state.semantic.request_rewarm();
        } else {
            state.semantic.mark_queried();
        }
    }
    hints.extend(plan.hints.iter().cloned());
    // The route is echoed from what actually answered (invariant 9), not from
    // the plan alone: a structural plan may still be served lexically.
    let mut route_match = plan.route_match;
    let mut route_tier = plan.route_tier;
    let mut semantic_ranking_identity = None;
    let mut fuzzy_matches = None;

    // The stamp and the file snapshot must describe the same index, or a token
    // is stamped with a state its own scope was never cut from: an apply landing
    // between the two reads produces a token bearing the newer stamp over the
    // older file list, and a resume then passes validation and partitions the
    // *new* scope at a boundary from the old one — skipping files inserted
    // before it. Reading the stamp on both sides and settling for a pair that
    // agrees costs nothing when nothing is happening, which is the normal case.
    //
    // A workspace churning through every attempt cannot produce a sound token at
    // all, so the scan runs and simply does not offer one.
    const STAMP_ATTEMPTS: usize = 4;
    let mut stamp_is_settled = false;
    let mut index_stamp = current_stamp(state);
    let mut all_files = state.engine.files();
    for _ in 0..STAMP_ATTEMPTS {
        let after = current_stamp(state);
        if after == index_stamp {
            stamp_is_settled = true;
            break;
        }
        index_stamp = after;
        all_files = state.engine.files();
    }
    let full_scope: Vec<String> = all_files
        .iter()
        .filter(|f| scope.keeps(f))
        .cloned()
        .collect();

    // A token from a previous partial scan drops the files that scan already
    // read. `full_scope` is sorted and the token names the first file nobody
    // finished, so the resumed scan starts exactly there.
    let scan_identity = continuation::ScanIdentity {
        session: &state.session,
        target: &params.target,
        route: effective_route_name(&plan.effective),
        query: &params.query,
        match_mode: &params.match_mode,
        case: &params.case,
        path_prefix: params.path_prefix.as_deref(),
        globs: &params.globs,
        languages: &params.languages,
    };
    let mut resumed_from: Option<String> = None;
    let mut expected_prefix = None;
    let full_scope = if let Some(at) = control.and_then(|control| control.start_at.as_ref()) {
        continuation::remaining(&full_scope, at).to_vec()
    } else {
        full_scope
    };
    let scoped: Vec<String> = match params.continuation_token.as_deref() {
        None => full_scope.clone(),
        // `skip` is applied again by the scanners over the remaining files, so a
        // resumed leg would skip that many matches a second time and lose the
        // first matches of the suffix. Each leg carries its own matches; page
        // within a leg, not across a resume.
        Some(_) if params.skip > 0 => {
            return fail(
                "continuationToken cannot be combined with skip. A resumed leg returns its own \
                 matches from where the previous leg stopped, and skip would be applied to those \
                 as well. Accumulate the legs, or re-run without the token.",
                &meta,
            );
        }
        Some(token) => match continuation::decode(token, &scan_identity, index_stamp) {
            // Refuse rather than serve: a resume over a scope the token does
            // not describe would skip or repeat files silently.
            Err(e) => return fail(&e.message(), &meta),
            Ok((resume_at, content)) => {
                expected_prefix = Some(content);
                let rest = continuation::remaining(&full_scope, &resume_at).to_vec();
                resumed_from = Some(resume_at);
                rest
            }
        },
    };

    // A structural plan is made before its tier is known: whether ast-grep can
    // answer depends on the *scoped files'* languages and on the pattern
    // compiling for one of them — both runtime facts. Settle that here, so a
    // degrade rewrites the plan onto the existing literal path (rather than
    // duplicating it) and the answer is never a silent empty structural result.
    // Split a scope into what a grammar-backed tier can actually read and
    // everything it cannot. Shared by the structural and symbols tiers because
    // both filter their scope the same way, and a tier that filters without
    // reporting what it dropped claims coverage it does not have.
    //
    // Every scoped file lands in exactly one bucket, because `coverage.inScopeFiles`
    // counts them all: any file missing from `targets` and unaccounted for here
    // would produce the `exhaustive: true` / `complete: false` contradiction this
    // whole split exists to remove.
    struct ScopeSplit {
        targets: Vec<(String, scout_structural::SupportLang)>,
        /// Languages present in the scope that this tier *did* read. Reported
        /// instead of the whole linked-grammar list: "answered natively for
        /// <every grammar in the build>" overstates what this answer covered.
        covered: std::collections::BTreeSet<&'static str>,
        /// Recognized languages with no linked grammar.
        uncovered: std::collections::BTreeSet<&'static str>,
        /// Scoped files whose language `language_of` does not recognize at all
        /// (`.vue`, `.svelte`, extensionless). They have no language to name, but
        /// they are still files the caller asked about and this tier never opened.
        unrecognized: usize,
    }

    impl ScopeSplit {
        /// Whether every scoped file was actually read. The single place the
        /// buckets are folded back together, so a new one cannot be added
        /// without deciding what it means for coverage.
        fn covers_whole_scope(&self) -> bool {
            self.uncovered.is_empty() && self.unrecognized == 0
        }
    }

    fn partition_by_grammar(scoped: &[String]) -> ScopeSplit {
        let mut split = ScopeSplit {
            targets: Vec::new(),
            covered: Default::default(),
            uncovered: Default::default(),
            unrecognized: 0,
        };
        for f in scoped {
            match language_of(f) {
                Some(lang) => match scout_structural::grammar_for(lang) {
                    Some(grammar) => {
                        split.targets.push((f.clone(), grammar));
                        split.covered.insert(lang);
                    }
                    None => {
                        split.uncovered.insert(lang);
                    }
                },
                None => split.unrecognized += 1,
            }
        }
        split
    }

    /// The tail of a coverage disclosure: what was left unread and why. Empty
    /// when the tier covered everything.
    fn uncovered_clause(
        uncovered: &std::collections::BTreeSet<&'static str>,
        unrecognized: usize,
        incompatible: &std::collections::BTreeSet<&'static str>,
        verb: &str,
    ) -> String {
        let mut parts = Vec::new();
        if !uncovered.is_empty() {
            parts.push(format!(
                "scoped files in {} have no shipped grammar",
                join_langs(uncovered)
            ));
        }
        if !incompatible.is_empty() {
            parts.push(format!(
                "this pattern does not compile for {}",
                join_langs(incompatible)
            ));
        }
        if unrecognized > 0 {
            parts.push(format!(
                "{unrecognized} scoped file(s) are in no recognized language"
            ));
        }
        format!("{}, so they were not {verb}", parts.join("; "))
    }

    /// `"rust, typescript"` — a comma-joined language list for a disclosure.
    fn join_langs(langs: &std::collections::BTreeSet<&'static str>) -> String {
        langs.iter().copied().collect::<Vec<_>>().join(", ")
    }

    let structural = match &plan.effective {
        Effective::Structural {
            fallback_fragment,
            prefilter_token,
        } => Some((fallback_fragment.clone(), prefilter_token.clone())),
        _ => None,
    };
    let mut structural_targets: Vec<(String, scout_structural::SupportLang)> = Vec::new();
    let mut structural_covers_scope = true;
    let mut structural_prefilter: Option<String> = None;
    if let Some((fallback_fragment, prefilter_token)) = structural {
        let split = partition_by_grammar(&scoped);
        // A pattern is written against one grammar's syntax, so a scope can hold
        // grammars it does not compile for. `search` silently skips those files
        // (and counts them scanned first), which would report full coverage over
        // files it never matched against — so they are separated here instead and
        // reported alongside the grammar-less ones.
        let split_covers = split.covers_whole_scope();
        let ScopeSplit {
            targets: grammared,
            covered: present,
            uncovered,
            unrecognized,
        } = split;
        let mut incompatible: std::collections::BTreeSet<&'static str> = Default::default();
        let mut targets = Vec::new();
        // Once per grammar, not once per file. The answer depends only on the
        // pattern and the grammar, and settling it costs several parses of the
        // pattern — a member pattern is also compiled inside a type — none of
        // which the search budget covers, because this runs before the scan.
        let mut compiles_for: HashMap<scout_structural::SupportLang, bool> = HashMap::new();
        for (f, grammar) in grammared {
            let usable = *compiles_for
                .entry(grammar)
                .or_insert_with(|| scout_structural::compiles(&plan.pattern, grammar));
            if usable {
                targets.push((f, grammar));
            } else if let Some(lang) = language_of(&f) {
                incompatible.insert(lang);
            }
        }
        let covered: std::collections::BTreeSet<&'static str> = present
            .iter()
            .copied()
            .filter(|l| !incompatible.contains(l))
            .collect();
        let usable = !targets.is_empty();

        if usable {
            structural_targets = targets;
            structural_prefilter = prefilter_token;
            // Partial native coverage, handled exactly as the symbols tier does
            // below: the pattern answers for the grammared files, and the
            // languages it could not parse are disclosed rather than silently
            // dropped. `exhaustive` is forced false at the search site.
            if !(split_covers && incompatible.is_empty()) {
                let langs = join_langs(&uncovered);
                meta.degraded = Some(format!(
                    "structural answered natively for {}; {}",
                    join_langs(&covered),
                    uncovered_clause(&uncovered, unrecognized, &incompatible, "searched")
                ));
                // The retry must carry a query that can actually match: searched
                // literally, the pattern's metavariables (`$NAME`, `$$$`) match
                // nothing. `fallback_fragment` is its metavariable-free part —
                // the same text the wholesale fallback below searches for. With
                // no such fragment there is no honest retry, so none is offered.
                hints.push(match fallback_fragment.as_deref() {
                    Some(fragment) => format!(
                        "for the uncovered languages ({langs}) retry with {{target: \"content\", \
                         match: \"literal\", query: \"{fragment}\"}} — the pattern's literal \
                         fragment, since metavariables cannot match literally"
                    ),
                    None => format!(
                        "the uncovered languages ({langs}) were not searched, and this \
                         pattern has no literal fragment to retry as a content search"
                    ),
                });
                structural_covers_scope = false;
            }
        } else {
            let reason = if present.is_empty() {
                format!(
                    "structural tier has no grammar for this scope (this build parses {})",
                    scout_structural::supported_grammars().join(", ")
                )
            } else {
                "structural tier could not parse this pattern for the scoped languages".to_string()
            };
            match fallback_fragment {
                Some(fragment) => {
                    meta.degraded = Some(format!("{reason}; searched literally for '{fragment}'"));
                    plan.pattern = fragment;
                    plan.effective = Effective::StrictContent(StrictMode::Literal);
                }
                None => {
                    meta.degraded = Some(format!("{reason}; the pattern had no literal fragment"));
                    plan.effective = Effective::EmptyResult;
                }
            }
            route_match = "literal";
        }
    }

    // A symbols plan, like a structural one, is settled here: whether a shipped
    // grammar covers the scoped files is a runtime fact. Files whose language
    // has a linked grammar answer natively from the tree-sitter outline; files
    // in a recognized-but-ungrammared language (e.g. python) are outside what
    // the native tier can see. When *no* file has a grammar we degrade wholesale
    // to the lexical fuzzy-identifier search; when only *some* do we still answer
    // natively, but must not report the result exhaustive over a scope it never
    // scanned — we disclose the uncovered languages instead (invariant 7).
    let mut symbol_targets: Vec<(String, scout_structural::SupportLang)> = Vec::new();
    let mut symbol_covers_scope = true;
    if matches!(plan.effective, Effective::SymbolOutline) {
        let split = partition_by_grammar(&scoped);
        symbol_covers_scope = split.covers_whole_scope();
        let symbol_covered = split.covered;
        let symbol_unrecognized = split.unrecognized;
        let symbol_uncovered = split.uncovered;
        symbol_targets = split.targets;
        if symbol_targets.is_empty() {
            meta.degraded = Some(format!(
                "symbols tier has no grammar for this scope (this build parses {}); \
                 answered with lexical fuzzy identifier search",
                scout_structural::supported_grammars().join(", ")
            ));
            hints.push(
                "for exhaustive occurrences retry with {target: \"content\", match: \"word\"} —                  repeating target: \"symbols\" stays on the fuzzy fallback"
                    .into(),
            );
            plan.effective = Effective::FuzzyIdentifiers;
            route_match = "fuzzy";
        } else if !symbol_covers_scope {
            // Partial native coverage: some scoped files are in a language with
            // no shipped grammar, so the outline never parsed them. Disclose it
            // and name the languages (the native answer stands for the rest)
            // rather than returning an "exhaustive" result that silently ignored
            // a python `def` in scope. `exhaustive` is forced false below.
            let langs = join_langs(&symbol_uncovered);
            meta.degraded = Some(format!(
                "symbols answered natively for {}; {}",
                join_langs(&symbol_covered),
                uncovered_clause(
                    &symbol_uncovered,
                    symbol_unrecognized,
                    &Default::default(),
                    "covered by the outline"
                )
            ));
            hints.push(format!(
                "for the uncovered languages ({langs}) retry with \
                 {{target: \"content\", match: \"word\"}} for an exhaustive occurrence search"
            ));
        }
    }

    let budget_ms = config.limits.find_budget_ms;
    let caps = StrictCaps {
        deadline: control.map_or_else(
            || crate::cli_limits::deadline(budget_ms),
            |control| control.deadline,
        ),
        // Clamp to the configured response cap: an unbounded request value
        // could otherwise return an entire minified one-line file.
        max_preview_chars: params.max_preview_chars.min(config.limits.preview_max),
    };
    let fuzzy_pool = config.limits.fuzzy_pool;
    // When a scope filter is active, keep paging fff until the filtered page
    // fills — the global top-N can be entirely out of scope (Codex) — bounded
    // so a narrow scope over a huge repo cannot loop unboundedly.
    let fetch_cap = if let Some(control) = control {
        control.candidate_cap
    } else if scope.is_active() {
        fuzzy_pool.saturating_mul(20).max(20_000)
    } else {
        fuzzy_pool
    };
    let need = params.skip.saturating_add(take);
    // The workspace this call actually searched, byte-identical to
    // `server_status`'s `root`. Bound once here and reported on every answer,
    // because a zero-hit result over the wrong tree is indistinguishable from
    // "this code does not exist". Not named `scope`: that is the
    // request's own narrowing filter, live in this scope as `ScopeFilter`.
    let searched_root = scout_core::paths::normalize_slashes(&state.paths.root.to_string_lossy());

    // Set by the exhaustive tiers (strict/structural/symbols); the ranked tiers
    // never promise coverage, so they leave it `None`.
    let mut coverage: Option<Coverage> = None;
    // A file inside the scanned prefix that could not be read or was over the
    // size cap. Tracked apart from `meta.partial`, which a budget stop also sets:
    // a resume starts *after* the prefix, so a gap inside it is never revisited,
    // and a later clean leg would let the accumulation claim `exhaustive` over
    // files nothing ever searched.
    let mut prefix_lost_coverage = false;
    let mut scan_fingerprint = None;
    let mut scan_complete = true;

    let _sequential_lease = if matches!(
        plan.effective,
        Effective::StrictPaths(_) | Effective::SymbolOutline | Effective::Structural { .. }
    ) {
        match state.pool.lease_until(
            1,
            scout_core::pool::Work::Interactive,
            caps.deadline,
            &|| false,
        ) {
            Some(lease) => Some(lease),
            None => {
                return fail(
                    "The find deadline expired while waiting for workers.",
                    &meta,
                );
            }
        }
    } else {
        None
    };
    let (matches, paging, exhaustive): (Vec<Value>, Value, bool) = match &plan.effective {
        Effective::StrictContent(mode) => {
            let q = scout_lexical::StrictQuery {
                pattern: &plan.pattern,
                mode: *mode,
                case_insensitive: plan.case_insensitive,
            };
            let out: StrictOutcome =
                match state
                    .engine
                    .strict_content(&scoped, &q, params.skip, take, &caps)
                {
                    Ok(o) => o,
                    Err(e) => return fail(&e, &meta),
                };
            scan_complete = !out.partial;
            scan_fingerprint = Some(out.fingerprint);
            meta.partial |= out.partial;
            prefix_lost_coverage |= out.skipped_unreadable;
            if out.changed_during_scan {
                return fail(
                    "Files changed between the count and preview passes. Restart the query without continuationToken.",
                    &meta,
                );
            }
            let exhaustive = !out.partial;
            coverage = Some(Coverage {
                scanned: out.scanned_files,
                in_scope: scoped.len(),
                stop: out.stop.clone(),
            });
            if out.total == 0 && exhaustive {
                hints.push(zero_hit_strict_hint(*mode, &searched_root, scoped.len()));
            }
            let items = out
                .window
                .iter()
                .map(|m| strict_item(state, m, params.path_style_absolute))
                .collect();
            let paging = paging_json(
                params.skip,
                take,
                out.total,
                // Never a floor: the exhaustive tiers count every match in
                // every file they read.
                false,
                out.window.len(),
            );
            (items, paging, exhaustive)
        }
        Effective::StrictPaths(mode) => {
            let q = scout_lexical::StrictQuery {
                pattern: &plan.pattern,
                mode: *mode,
                case_insensitive: plan.case_insensitive,
            };
            let out = match scout_lexical::strict::scan_paths(&scoped, &q, params.skip, take, &caps)
            {
                Ok(o) => o,
                Err(e) => return fail(&e, &meta),
            };
            scan_complete = !out.partial;
            scan_fingerprint = Some(out.fingerprint);
            meta.partial |= out.partial;
            prefix_lost_coverage |= out.skipped_unreadable;
            let exhaustive = !out.partial;
            coverage = Some(Coverage {
                scanned: out.scanned_files,
                in_scope: scoped.len(),
                stop: out.stop.clone(),
            });
            if out.total == 0 && exhaustive {
                hints.push(zero_hit_strict_hint(*mode, &searched_root, scoped.len()));
            }
            let items = out
                .window
                .iter()
                .map(|m| strict_item(state, m, params.path_style_absolute))
                .collect();
            let paging = paging_json(
                params.skip,
                take,
                out.total,
                // Never a floor: the exhaustive tiers count every match in
                // every file they read.
                false,
                out.window.len(),
            );
            (items, paging, exhaustive)
        }
        Effective::FuzzyFiles => {
            let (hits, index_partial, capped) = scoped_fuzzy_files(
                state,
                &plan.pattern,
                &scope,
                fuzzy_pool,
                fetch_cap,
                caps.deadline,
            );
            meta.partial |= index_partial;
            let ranked: Vec<Value> = hits
                .into_iter()
                .map(|h| {
                    json!({
                        "path": fmt(state, &h.path, params.path_style_absolute),
                        "preview": h.path,
                        "score": h.score,
                        "language": language_of(&h.path),
                    })
                })
                .collect();
            let (window, total) = snapshot_window(ranked, params.skip, take, &mut fuzzy_matches);
            let returned = window.len();
            (
                window,
                paging_json(params.skip, take, total, capped, returned),
                false,
            )
        }
        Effective::FuzzyContent | Effective::FuzzyIdentifiers => {
            let (content, content_partial, content_capped) = scoped_fuzzy_content(
                state,
                &plan.pattern,
                &scope,
                fuzzy_pool,
                if matches!(plan.effective, Effective::FuzzyIdentifiers) {
                    fetch_cap / 2
                } else {
                    fetch_cap
                },
                control.map_or(state.fuzzy_budget_ms, |control| {
                    control.deadline.map_or(0, |deadline| {
                        deadline
                            .saturating_duration_since(Instant::now())
                            .as_millis()
                            .max(1) as u64
                    })
                }),
            );
            meta.partial |= content_partial;
            let mut capped = content_capped;
            let mut ranked: Vec<(i32, Value)> = content
                .into_iter()
                .map(|h| {
                    (
                        h.score,
                        json!({
                            "path": fmt(state, &h.path, params.path_style_absolute),
                            "line": h.line,
                            "column": h.column,
                            "preview": h.preview,
                            "matchSpans": h.spans,
                            "score": h.score,
                            "language": language_of(&h.path),
                        }),
                    )
                })
                .collect();
            if matches!(plan.effective, Effective::FuzzyIdentifiers) {
                // The B1 symbols degradation merges fuzzy file-name hits in;
                // no fabricated `symbol` objects (degradation table).
                let (files, files_partial, files_capped) = scoped_fuzzy_files(
                    state,
                    &plan.pattern,
                    &scope,
                    fuzzy_pool,
                    fetch_cap.div_ceil(2),
                    caps.deadline,
                );
                meta.partial |= files_partial;
                capped |= files_capped;
                ranked.extend(files.into_iter().map(|h| {
                    (
                        h.score,
                        json!({
                            "path": fmt(state, &h.path, params.path_style_absolute),
                            "preview": h.path,
                            "score": h.score,
                            "language": language_of(&h.path),
                        }),
                    )
                }));
            }
            ranked.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
            let ranked: Vec<Value> = ranked.into_iter().map(|(_, v)| v).collect();
            let hit_cap = capped;
            let (window, total) = snapshot_window(ranked, params.skip, take, &mut fuzzy_matches);
            let returned = window.len();
            (
                window,
                paging_json(params.skip, take, total, hit_cap, returned),
                false,
            )
        }
        Effective::Semantic => {
            // The router only plans Semantic when the tier is available, so this
            // is present. `search` scores every chunk and truncates to k, so a
            // large k is ~free: with a scope active the top-k could be entirely
            // out of scope, so retrieve the whole index and filter (exact count);
            // otherwise fetch just the page (the ranked tail beyond `need` is
            // truncated, so the total is a floor).
            let engine = semantic
                .as_ref()
                .expect("Effective::Semantic is planned only when the tier is available");
            let k = if scope.is_active() {
                engine.len().max(need)
            } else {
                need
            };
            let out = engine.search(&plan.pattern, k);
            semantic_ranking_identity = out.ranking_identity;
            if semantic_ranking_identity.is_none() {
                meta.degraded = Some("Semantic query embedding failed.".to_string());
                hints.push("Retry the query, or use target: content with match: literal for a lexical search.".to_string());
            }
            meta.partial |= out.partial;
            // `target: semantic` is the request; this is what actually answered.
            // Read off the matches, and read after scoping below, because a
            // scoped query fuses the whole workspace and then filters: when every
            // lexical hit falls outside the scope, what comes back is dense-only
            // and calling it `hybrid` would name a tier that shaped nothing.
            route_tier = "semantic";
            // Only a floor when the index genuinely holds more than we asked for:
            // an index of exactly `need` chunks returns a full page with nothing
            // beyond it, and must not advertise a next page.
            let truncated = !scope.is_active() && out.matches.len() >= need && engine.len() > need;
            let kept: Vec<_> = out
                .matches
                .into_iter()
                .filter(|m| scope.keeps(&m.path))
                .collect();
            // Page **before** naming the tier, not merely after scoping. The
            // window is what the caller receives, and page two of a query whose
            // only lexical hit sat on page one is a dense-only answer however
            // the whole ranking was produced. Deciding from `kept` would label
            // it `hybrid` on the strength of a match it never sees.
            let (paged, total_matches) = page(kept, params.skip, take);
            if scout_semantic::SemanticOutcome::fused(&paged) {
                route_tier = "hybrid";
            }
            let ranked: Vec<Value> = paged
                .into_iter()
                .map(|m| {
                    // Chunk-granular (whole lines), so a line range but no column
                    // — like target=files, which also omits column.
                    json!({
                        "path": fmt(state, &m.path, params.path_style_absolute),
                        "line": m.start_line,
                        "endLine": m.end_line,
                        "preview": cap_preview(&m.preview, caps.max_preview_chars),
                        "score": m.score,
                        "language": language_of(&m.path),
                    })
                })
                .collect();
            // Already the window: `page` ran above so the tier could be read off
            // it. `total` is still the count before paging, which is what
            // `paging_json` documents.
            let returned = ranked.len();
            (
                ranked,
                paging_json(params.skip, take, total_matches, truncated, returned),
                false,
            )
        }
        Effective::Structural { .. } => {
            let caps = StructuralCaps {
                deadline: control.map_or_else(
                    || crate::cli_limits::deadline(budget_ms),
                    |control| control.deadline,
                ),
                max_preview_chars: params.max_preview_chars.min(config.limits.preview_max),
                parse_cap: control.map_or(config.limits.structural_parse_cap, |control| {
                    control.parse_cap
                }),
            };
            let out = scout_structural::search(
                state.engine.root(),
                &structural_targets,
                &plan.pattern,
                structural_prefilter.as_deref(),
                params.skip,
                take,
                &caps,
            );
            scan_complete = !out.partial;
            scan_fingerprint = Some(out.fingerprint);
            meta.partial |= out.partial;
            route_tier = "structural";
            // Scoped files in a language with no grammar were never opened, so
            // the answer does not cover the scope the caller asked about — the
            // completeness contract makes that `exhaustive: false`, disclosed
            // above. Counting only the grammared files instead would report
            // scannedFiles == inScopeFiles and hide the gap entirely.
            let exhaustive = !out.partial && structural_covers_scope;
            coverage = Some(Coverage {
                scanned: out.scanned_files,
                in_scope: scoped.len(),
                stop: out.stop.clone(),
            });
            if out.total == 0 && exhaustive {
                // A pattern is parsed standalone, so it must be valid at the
                // grammar's root: `void $NAME() { $$$ }` parses as a local
                // function and never matches a method inside a class. Say so —
                // otherwise a zero-hit answer looks like "no such code". Gate on
                // `exhaustive` (like the strict path): a scan cut short by the
                // deadline or parse cap may have unscanned files that do match,
                // so "rewrite the pattern" would be misleading advice.
                //
                // The old advice was to wrap a nested construct in its parent.
                // Measurement says that is wrong. In Rust
                // `fn $NAME(&self) { $$$ }` matches a method, and the wrapped
                // form `impl $T { fn $NAME(&self) { $$$ } }` matches nothing.
                // The example the hint printed did not even compile. It fell
                // back to a literal search, found `public class`, and looked
                // like a working pattern.
                //
                // Every claim here is measured. Modifiers are part of the
                // shape: `class $C { $$$ }` misses `public class Widget`. The
                // worked example sits in backticks because
                // `the_structural_hint_example_matches_real_code` extracts it,
                // runs it, and requires the structural tier to answer.
                //
                // The C# example is a *member*, which this hint used to call
                // impossible and send to `target: symbols`. Issue #420 fixed
                // the cause — a member parses standalone as a top-level
                // statement, so it matched no declaration — and the advice now
                // names the case that really does return nothing: a body
                // written with one member matches only a body of exactly one.
                hints.push(format!(
                    "no structural matches. A pattern matches the whole shape of a node. \
                     Write the pattern for the construct itself. Include the modifiers. \
                     In C#, `public void $NAME($$$) {{ $$$ }}` matches a method. Naming one \
                     member inside a type body matches only a type whose body is exactly \
                     that member. Write the pattern for the member alone. {}",
                    searched_scope_note(&searched_root, scoped.len()),
                ));
            }
            let items = out
                .window
                .iter()
                .map(|m| {
                    json!({
                        "path": fmt(state, &m.path, params.path_style_absolute),
                        "line": m.line,
                        "column": m.column,
                        "endLine": m.end_line,
                        "endColumn": m.end_column,
                        "preview": m.preview,
                        "matchSpans": m.spans,
                        "nodeKind": m.node_kind,
                        "language": language_of(&m.path),
                    })
                })
                .collect();
            let paging = paging_json(
                params.skip,
                take,
                out.total,
                // Never a floor: the exhaustive tiers count every match in
                // every file they read.
                false,
                out.window.len(),
            );
            (items, paging, exhaustive)
        }
        Effective::SymbolOutline => {
            let caps = StructuralCaps {
                deadline: control.map_or_else(
                    || crate::cli_limits::deadline(budget_ms),
                    |control| control.deadline,
                ),
                max_preview_chars: params.max_preview_chars.min(config.limits.preview_max),
                parse_cap: control.map_or(config.limits.structural_parse_cap, |control| {
                    control.parse_cap
                }),
            };
            let out = scout_structural::symbols(
                state.engine.root(),
                &symbol_targets,
                Some(&plan.pattern),
                plan.case_insensitive,
                params.skip,
                take,
                &caps,
            );
            scan_complete = !out.partial;
            scan_fingerprint = Some(out.fingerprint);
            meta.partial |= out.partial;
            route_tier = "treesitter";
            // Uncovered non-grammar files in scope mean the outline did not scan
            // the whole scope, so the answer is not exhaustive (disclosed above).
            let exhaustive = !out.partial && symbol_covers_scope;
            coverage = Some(Coverage {
                scanned: out.scanned_files,
                in_scope: scoped.len(),
                stop: out.stop.clone(),
            });
            let items = out
                .window
                .iter()
                .map(|m| {
                    json!({
                        "path": fmt(state, &m.path, params.path_style_absolute),
                        "line": m.line,
                        "column": m.column,
                        "endLine": m.end_line,
                        "endColumn": m.end_column,
                        "preview": m.preview,
                        "matchSpans": m.spans,
                        "nodeKind": m.node_kind,
                        "language": language_of(&m.path),
                        // Emitted only because a native symbol tier answered — the
                        // fuzzy degradation omits it (invariant: no fabricated symbols).
                        "symbol": { "name": m.name, "kind": m.kind, "container": m.container },
                    })
                })
                .collect();
            let paging = paging_json(
                params.skip,
                take,
                out.total,
                // Never a floor: the exhaustive tiers count every match in
                // every file they read.
                false,
                out.window.len(),
            );
            (items, paging, exhaustive)
        }
        Effective::EmptyResult => (
            Vec::new(),
            paging_json(params.skip, take, 0, false, 0),
            false,
        ),
    };

    // Disclose a truncated exhaustive scan FIRST: it reframes every other hint (and the
    // match list itself) as covering only part of the scope.
    if let Some(c) = &coverage
        && let Some(h) = c.hint(budget_ms)
    {
        hints.insert(0, h);
    }

    // Only the lexical strict scans check their deadline at the top of the file
    // loop, so only there does a budget stop name a file nobody started. The
    // structural and symbols tiers re-check *after* parsing and walking a file —
    // one large file can exhaust the budget by itself — so their stop names a
    // fully-searched file, and a resume beginning at it would return that file's
    // matches a second time to a caller accumulating legs.
    let resumable_tier = matches!(
        plan.effective,
        Effective::StrictContent(_) | Effective::StrictPaths(_)
    );

    // Recheck the previously scanned prefix after the new leg. This detects edits
    // during the suffix scan before the OS watcher delivers an event.
    // Verification has its own bounded budget; a budget stop cannot bypass it.
    if let (Some(at), Some(expected)) = (&resumed_from, &expected_prefix) {
        let deadline = crate::cli_limits::deadline(budget_ms);
        let mut prefix = scout_core::scan::ScanFingerprint::default();
        for path in full_scope
            .iter()
            .take_while(|path| path.as_str() < at.as_str())
        {
            if deadline.is_some_and(|end| Instant::now() >= end) {
                return fail(
                    "The earlier scan prefix could not be verified within the time budget. Narrow the scope or restart Scout with --find-budget. Without a CLI override, you can increase limits.find-budget-ms.",
                    &meta,
                );
            }
            let digest = if matches!(plan.effective, Effective::StrictPaths(_)) {
                scout_core::scan::path_fingerprint(path)
            } else {
                let read = scout_core::scan::read_scannable(&state.paths.root.join(path));
                scout_core::scan::file_fingerprint(path, &read)
            };
            prefix.push(digest);
        }
        if prefix.finish() != *expected {
            return fail(
                "Files in the earlier scan prefix changed. Restart the query without continuationToken.",
                &meta,
            );
        }
        if let Some(scanned) = &scan_fingerprint {
            prefix.extend(scanned);
            scan_fingerprint = Some(prefix);
        }
    }
    let content_identity = scan_fingerprint.as_ref().map(|f| f.finish());

    // A resumed leg trusts a prefix it did not scan. The token was checked against
    // the index at the start of the call, but the background flusher can apply an
    // edit while this leg is still reading the suffix - to a file in that skipped
    // prefix - and nothing would notice. The accumulation would then be missing
    // whatever that edit added, while every leg reported success. Checked here
    // rather than trusted, and only for a resume: a first leg makes no claim about
    // anything it did not read.
    if resumed_from.is_some() && current_stamp(state) != index_stamp {
        return fail(
            "The workspace changed while this resumed scan was running, so the files the earlier \
             leg already searched may no longer match what is on disk. Re-run the search without \
             the continuationToken.",
            &meta,
        );
    }

    if fuzzy_matches.is_none() && (paging["hasMore"] == true || params.skip > 0) {
        let stable = state.watcher_active
            && stamp_is_settled
            && scan_complete
            && !(meta.partial && route_match == "fuzzy")
            && current_stamp(state) == index_stamp
            && (!semantic_route || semantic_ranking_identity.is_some());
        meta.page_identity = Some(if stable {
            page_identity(
                generation,
                index_stamp,
                // The page-level hybrid label can vary within one stable ranking.
                effective_route_name(&plan.effective),
                content_identity
                    .as_deref()
                    .or(semantic_ranking_identity.as_deref()),
            )
        } else {
            // A unique identity prevents an unstable page from matching any other page.
            hints.push(if state.watcher_active {
                "This scan did not complete or the workspace changed. Discard accumulated pages. Restart with a narrower scope after the workspace settles.".to_string()
            } else {
                "Offset pages need a watcher for a stable identity. Enable the watcher or narrow the scope to one page.".to_string()
            });
            uuid::Uuid::new_v4().to_string()
        });
    }

    let leg_returned_everything_it_scanned = returned_all_it_found(&paging);

    // A token says "everything before this point is done", so it is issued only when
    // every way of breaking that promise has been ruled out. Each condition below
    // says which one it rules out; two are worth stating here because neither is
    // visible at the point it is checked.
    //
    // `skip`: the guard above refuses a token supplied *with* skip, but a first leg
    // that used skip and stopped before consuming it has nowhere to record the
    // remainder. The resumed call must drop skip to pass that guard, so it would
    // return the first match of the suffix instead of the nth the caller asked for.
    //
    // `prefix_lost_coverage`: scan_one_file marks the outcome partial and keeps
    // going for a file it cannot read or one over the size cap. Those files are not
    // the stop, so nothing else here notices them - and a later clean leg would then
    // report `exhaustive: true` over an accumulation that never searched them.

    let continuation_token = coverage.as_ref().and_then(|c| {
        let stop = c.stop.as_ref().filter(|s| s.reason == StopReason::Budget)?;
        // A resume that begins where the last one did, having finished nothing,
        // would be handed back the same token forever. One file that cannot be
        // searched inside the budget is a scope or budget problem, and saying so
        // beats a loop the caller cannot see they are in.
        let made_progress = resumed_from.as_deref() != Some(stop.at.as_str()) || c.scanned > 0;
        (resumable_tier
            && stamp_is_settled
            && made_progress
            && leg_returned_everything_it_scanned
            && params.skip == 0
            && !prefix_lost_coverage
            // Without a watcher nothing feeds the gate, so no edit ever reaches
            // the stamp the token is validated against. A file in the finished
            // prefix could then change between legs and the resume would skip it
            // while every check still passed - the token would be checking a
            // clock that stopped.
            && state.watcher_active)
            .then(|| {
                continuation::encode(
                    &scan_identity,
                    index_stamp,
                    &stop.at,
                    content_identity
                        .as_deref()
                        .expect("strict scans have fingerprints"),
                )
            })
    });
    if continuation_token.is_some() {
        hints.push(
            "Pass continuationToken back to resume where this scan stopped. Use the same \
             query and scope. Do not re-run from the beginning."
                .to_string(),
        );
    } else if let Some(stop) = coverage
        .as_ref()
        .and_then(|c| c.stop.as_ref())
        .filter(|s| s.reason == StopReason::Budget && resumable_tier)
    {
        // Withheld, not forgotten. A caller told to accumulate legs needs to know
        // which case it is in, because each has a different way out.
        let scanned = coverage.as_ref().map_or(0, |c| c.scanned);
        if resumed_from.as_deref() == Some(stop.at.as_str()) && scanned == 0 {
            hints.push(format!(
                "NO RESUME OFFERED: '{}' alone did not finish inside the {}s budget, so this leg \
                 covered no new files and another token would return you here. Narrow the scope \
                 past that file (scope.pathPrefix, scope.globs, scope.languages), or raise \
                 limits.find-budget-ms in .glider/scout/config.toml if no CLI override is set. Otherwise, restart Scout with a larger --find-budget.",
                stop.at,
                budget_ms.div_ceil(1000)
            ));
        } else if !leg_returned_everything_it_scanned {
            hints.push(if resumed_from.is_some() {
                "NO RESUME OFFERED: this leg found more matches than it returned. \
                 Repeat this token with a larger take. A resumed scan cannot use skip. \
                 If take reaches its maximum, start a new search with a narrower scope."
                    .to_string()
            } else {
                "NO RESUME OFFERED: this leg found more matches than it returned, and resuming \
                 would start after the files holding the rest. Raise take (or page with skip) \
                 until this leg returns everything it found, then resume."
                    .to_string()
            });
        } else if params.skip > 0 {
            hints.push(
                "NO RESUME OFFERED: this call used skip, and a resumed leg cannot carry the \
                 remaining skip count - it would return the first match of the next stretch \
                 instead of the one you asked for. Re-run without skip to resume, or page \
                 within this leg."
                    .to_string(),
            );
        } else if prefix_lost_coverage {
            hints.push(
                "NO RESUME OFFERED: a file in the part already scanned could not be read or was \
                 over the size cap, and a resume starts after that point - so no later leg would \
                 ever cover it, and the accumulated result could not honestly report exhaustive."
                    .to_string(),
            );
        } else if !state.watcher_active {
            hints.push(
                "NO RESUME OFFERED: the file watcher is not running, so an edit between legs \
                 would not be detected and a resume could silently skip it. Restart the server \
                 to resume budget-stopped scans."
                    .to_string(),
            );
        } else if !stamp_is_settled {
            hints.push(
                "NO RESUME OFFERED: the index changed while this scan was being set up, so a \
                 resume point could not be pinned to the files that were searched. Re-run once \
                 the workspace settles."
                    .to_string(),
            );
        }
    }

    // The caller stated a match mode and another one answered. Every rewrite
    // above states its own reason, and the router no longer lets query shape
    // overrule a strict request at all — this is the guard for the arms that do
    // neither, so a dropped request can never be silent again. It
    // reads the *final* match, after the structural and symbols tiers settle, so
    // a runtime rewrite is covered too. `data.route` already carries the truth;
    // this puts it in the field a caller reads for a downgraded answer, and it
    // adds to a runtime reason rather than replacing it.
    if let Some(requested) = plan.requested_match.filter(|r| *r != route_match) {
        let dropped = format!("requested match '{requested}'; answered with '{route_match}'");
        meta.degraded = Some(match meta.degraded.take() {
            Some(reason) => format!("{reason}; {dropped}"),
            None => dropped,
        });
    }

    // The route that answered, for telemetry. Read from the same locals the
    // envelope below echoes, and after every runtime rewrite has settled, so the
    // reported route is the one the caller was actually served. Only the success
    // path emits: a `find` that failed is already counted as a `tool_call` with
    // `outcome: error`, and it has no route to report.
    if control.is_none() {
        state
            .telemetry
            .record_find_route(crate::telemetry::FindRoute {
                target: params.target.as_str(),
                resolved_target: plan.route_target,
                // A `/re/` or "quoted" marker in the query IS the request, and it beats the
                // `match` argument (router::resolve). Reporting the raw argument would count
                // every marked call as `auto` and invent a requested/resolved gap — the exact
                // measurement this event exists for.
                match_mode: plan.requested_match.unwrap_or("auto"),
                resolved_match: route_match,
                tier: route_tier,
                degraded: meta.degraded.is_some(),
                exhaustive,
                partial: meta.partial,
                // Whether the call answered at all, never how much (privacy: a count
                // fingerprints the repository).
                has_matches: !matches.is_empty(),
                duration: meta.started.elapsed(),
            });
    }

    if exhaustive
        && !meta.partial
        && paging["total"] == 0
        && params.skip == 0
        && resumed_from.is_none()
        && params.continuation_token.is_none()
    {
        hints.push("This search excludes ignored files, including linked worktrees under ignored paths. Use load only if you intended another checkout.".to_string());
    }

    let envelope = ok(
        json!({
            "collector": control.map(|_| json!({"contentIdentity":content_identity,"scanDigests":scan_fingerprint.as_ref().map(|fingerprint|fingerprint.digests()),"lostCoverage":prefix_lost_coverage,"resumable":resumable_tier,"stopReason":coverage.as_ref().and_then(|coverage|coverage.stop.as_ref()).map(|stop| match stop.reason {StopReason::Budget=>"budget",StopReason::ParseCap=>"parse_cap"})})),
            "query": params.query,
            "route": { "target": plan.route_target, "match": route_match, "tier": route_tier },
            "exhaustive": exhaustive,
            // Only the exhaustive tiers make a coverage promise, so only they
            // report against it; the ranked tiers omit the field entirely.
            "coverage": coverage.as_ref().map(|c| json!({
                "scannedFiles": c.scanned,
                "inScopeFiles": c.in_scope,
                "complete": c.complete(),
                "stoppedAt": c.stop.as_ref().map(|s| &s.at),
                // Present when this call resumed an earlier partial scan, so the
                // counts above are read as this leg's, not the whole scope's.
                "resumedFrom": resumed_from,
            })),
            // Absent unless the scan stopped on its budget and can be resumed.
            "continuationToken": continuation_token,
            "matches": matches,
            "paging": paging,
            "hints": hints,
            // What was actually searched, as against the request's `scope`
            // argument, which is what to narrow to. Present on every answer so
            // an empty result can never be read as "absent from the codebase"
            // when it really means "absent from a tree you did not mean".
            "scope": { "root": searched_root },
        }),
        &meta,
    );
    if control.is_some() {
        return envelope;
    }
    let mut public_envelope: Value = serde_json::from_str(&envelope).unwrap();
    public_envelope["data"]
        .as_object_mut()
        .unwrap()
        .remove("collector");
    let envelope = public_envelope.to_string();
    match fuzzy_matches {
        Some(matches) => state
            .fuzzy_snapshots
            .capture(
                snapshot_key,
                serde_json::from_str(&envelope).unwrap(),
                matches,
                params.skip,
                take,
            )
            .to_string(),
        None => envelope,
    }
}

/// Retry advice for a strict search that genuinely found nothing — only ever
/// attached when the scan covered its whole scope, so it can safely say the
/// query is the problem.
///
/// `word` gets its own text because its empty result is the most misread one in
/// the surface: it wraps the query in `\b…\b`, so a query that is merely a
/// prefix of the real identifier matches nothing, and smart-case makes any
/// capitalized query case-sensitive on top of that.
fn zero_hit_strict_hint(mode: StrictMode, root: &str, in_scope: usize) -> String {
    let advice = match mode {
        StrictMode::Word => {
            "no strict matches. match: \"word\" searches \\bQUERY\\b, so it does not match an \
             identifier the query is only part of (\"Scorm\" misses \"ScormEngine\" — the next \
             character is a word character), and smart-case makes a capitalized query \
             case-sensitive (\"Scorm\" misses \"SCORM\"). Retry with {match: \"literal\"} for \
             substring occurrences, {case: \"insensitive\"} to ignore casing, or {match: \
             \"fuzzy\"} for a ranked guess."
        }
        _ => "no strict matches; a fuzzy retry may help: {match: \"fuzzy\"}",
    };
    format!("{advice} {}", searched_scope_note(root, in_scope))
}

/// The scope disclosure appended to every zero-hit hint.
///
/// A clean exhaustive scan is the most dangerous empty result scout returns: it
/// reads as proof the code does not exist, when it equally means the server is
/// rooted at a tree the caller did not mean. Naming the root and the file count
/// at the point of use makes that distinguishable without a `server_status`
/// round trip the tool docs never told anyone to make.
fn searched_scope_note(root: &str, in_scope: usize) -> String {
    format!(
        "Searched {in_scope} in-scope files under root {root}. The target may sit outside \
         this indexed scope. This empty result is then not evidence of absence."
    )
}

/// How many of the costliest files `server_status` names. Enough to see a
/// pattern, few enough that the report stays readable.
const COSTLIEST_REPORTED: usize = 5;

/// The `tiers.semantic` object: readiness, and — once there is an index — what
/// the build actually did.
///
/// The stats exist because every defect found in this tier was found by
/// building an index and reading the results back through a hand-built harness:
/// lockfiles drowning an ADR, translation bundles taking the top three places
/// for a question about file watchers, a .NET manifest taking the top two *and*
/// dominating the build. A caller can now see that itself, and
/// `semantic.exclude` is the knob it can turn in response.
fn semantic_status(state: &AppState, workspace_files: usize) -> serde_json::Value {
    // Provisioning/loading report `available:false` with a reason that says so,
    // which is how a client tells "not yet" from "broken" while a one-time
    // model download runs. One status snapshot and one engine snapshot drive both
    // `reason` and the structured state, so a Warming→Ready flip mid-call
    // cannot leave a build reason beside a `ready` state.
    let status = state.semantic.status();
    let reason = status.reason();
    let engine = state.semantic.get();
    // The same structured state/percent/ETA that `find` carries inline, so the two
    // surfaces never disagree. Additive: merged over the fields below.
    let sem = crate::state::semantic_meta(&status, engine.as_ref().map(|e| e.progress()));
    let Some(engine) = engine else {
        let mut base = match reason {
            None => json!({ "available": true }),
            Some(reason) => json!({ "available": false, "reason": reason }),
        };
        merge_semantic_state(&mut base, &sem);
        return base;
    };
    let stats = engine.stats(COSTLIEST_REPORTED);
    // Which device embedded this repository. A build takes minutes, so "did the
    // GPU actually run?" is a real question, and a fallback that answers it only
    // in a log line is a fallback nobody sees.
    let (device, device_note) = engine.device();
    let mut out = json!({
        "available": reason.is_none(),
        "device": device,
        "chunks": stats.chunks,
        "lexicalChunks": stats.lexical_chunks,
        "embeddedFiles": stats.embedded_files,
        "withdrawn": stats.withdrawn.iter()
            .map(|(reason, n)| json!({ "reason": reason, "files": n }))
            .collect::<Vec<_>>(),
        // A withdrawn file leaves no record in the store, so these counts do not
        // survive a restart and are rebuilt by the reconcile that runs *behind*
        // an already-`Ready` store. Without this, "nothing is filtered in your
        // repository" and "I have not looked yet" are the same empty list.
        "withdrawnComplete": stats.withdrawn_complete,
        "costliestFiles": stats.costliest.iter()
            .map(|(path, chunks)| json!({ "path": path, "chunks": chunks }))
            .collect::<Vec<_>>(),
    });
    if let Some(note) = device_note {
        out["deviceNote"] = json!(note);
    }
    if let Some(reason) = reason {
        out["reason"] = json!(reason);
        // A boolean cannot say how far a cold build has got, which N1 called
        // out: the tier reported only "building the semantic index" for the
        // whole of a 21-minute build.
        out["progress"] = json!({
            "examinedFiles": stats.examined_files,
            "workspaceFiles": workspace_files,
        });
    }
    merge_semantic_state(&mut out, &sem);
    out
}

/// Copy the structured tier-state fields — `state`, and while building
/// `percentComplete`/`etaSeconds` — into a `server_status` semantic object,
/// leaving its existing `available`/`reason`/`progress` fields untouched.
fn merge_semantic_state(out: &mut serde_json::Value, sem: &serde_json::Value) {
    for key in ["state", "percentComplete", "etaSeconds"] {
        if let Some(v) = sem.get(key) {
            out[key] = v.clone();
        }
    }
}

pub fn server_status(state: &AppState) -> String {
    server_status_since(state, Instant::now())
}

/// `server_status` whose `durationMs` runs from `started`. `load` renders its
/// success response through here with the start it captured before the rebuild,
/// so the reported duration covers the config read, index build, and watcher
/// startup rather than only the serialization that follows.
pub fn server_status_since(state: &AppState, started: Instant) -> String {
    let mut meta = Meta::since(state.gate.revision(), state.generation, started);
    let files = state.engine.files();
    // Every query drains through `flush_before_read`, which takes the gate's
    // apply lock. When an apply wedges, `server_status` is the one call that
    // still returns - and it used to return an all-green picture: every tier
    // available, the watcher active, in tens of milliseconds, while `sync` and
    // `find` blocked indefinitely. These three clocks are read
    // without that lock, so they answer during the wedge and describe it.
    let apply = apply_health(state);
    let data = json!({
        // Which build is answering. A client reads the tool descriptions from
        // the handshake and the behavior from the process, and those come from
        // different places: an old server on PATH against a new checkout
        // presents as a tool description that lies about what it does. The only
        // way to tell them apart was to excavate the commit log. One field
        // answers it in one call.
        "version": env!("CARGO_PKG_VERSION"),
        // A loaded workspace answers `loaded: true` so a caller can read the one
        // field uniformly; the unloaded status (see `server_status_unloaded`)
        // answers `false` and omits the index-scoped blocks.
        "loaded": true,
        "root": scout_core::paths::normalize_slashes(&state.paths.root.to_string_lossy()),
        // Settings that still work but no longer do anything, because the
        // semantic tier went off by default. Reported rather than warned about
        // at startup: stderr on a stdio server goes wherever the client decided,
        // which is usually nowhere anyone reads.
        "obsoleteSettings": state.obsolete_settings,
        "indexedFiles": files.len(),
        "indexRevision": state.gate.revision(),
        // The scope rules behind `indexedFiles`. Case folding is here because
        // its failure mode is invisible from the outside: a repository whose
        // `.gitignore` is lowercase while its directories are not is fully
        // ignored by git and, before #287, fully indexed by scout. The only way
        // to notice was to read the costliest-files table and recognise a
        // restored package tree. The source is reported alongside the value
        // because "not folding" has a different fix depending on whether the
        // repository said so or nobody asked.
        "membership": {
            "indexHidden": state.config.index_hidden,
            "extraIgnoreGlobs": state.config.ignore.len(),
            "gitignoreCaseInsensitive": state.config.folds_gitignore_case(),
            "gitignoreCaseSource": state.config.gitignore_case_source(),
        },
        "watcher": {
            "active": state.watcher_active,
            "pendingChanges": state.gate.pending_changes(),
            // A backlog older than the debounce window cap by orders of
            // magnitude means the flusher is not landing. `pendingChanges`
            // alone is a point-in-time count, so a frozen backlog and a busy
            // one look identical.
            "backlogAgeSeconds": apply.backlog_age_seconds,
            "applyInFlightSeconds": apply.in_flight_seconds,
            "secondsSinceLastApply": apply.since_last_apply_seconds,
            "stalled": apply.stalled,
            "stalledReason": apply.stalled_reason,
        },
        "tiers": {
            "lexical":    { "available": true, "fuzzy": state.engine.fuzzy_available() },
            "structural": { "available": true, "grammars": scout_structural::supported_grammars() },
            "semantic":   semantic_status(state, files.len()),
            "lsp":        { "available": false, "reason": "arrives in a later scout version (B6)" },
        },
        // What a query gets while the embedding build runs, so the guarantee is
        // observable rather than asserted in a comment. On a host with capacity
        // 1-2 the reserve cannot be held and a query really does fall to the
        // single-worker floor - the case most worth being able to see, and the
        // one a caller would otherwise have to infer from a slow scan.
        "workers": {
            "capacity": state.pool.capacity(),
            "reservedForInteractive": state.pool.reserved_for_interactive(),
        },
        "siblings": { "glider": state.siblings.glider, "tglider": state.siblings.tglider },
        "storeBytes": state.paths.store_bytes(),
        // A store that has not been written in days while the process burns CPU
        // says the work is producing no index output. That was only visible from
        // the filesystem before.
        "storeWrittenSecondsAgo": state.paths.seconds_since_store_write(),
        "license": license::license_status(),
        "telemetry": { "enabled": state.telemetry.enabled() },
        // Whether send_feedback can send, why not, and what this session has left.
        "feedback": state.feedback.status_json(),
    });
    // A client that ignores the new fields still gets a signal, because
    // meta.degraded is already in the envelope and already read.
    if let Some(reason) = apply.stalled_reason.as_deref() {
        meta.degraded = Some(reason.to_string());
    }
    ok(data, &meta)
}

/// The apply-path clocks, and whether they say the index is stalled.
struct ApplyHealth {
    backlog_age_seconds: Option<u64>,
    in_flight_seconds: Option<u64>,
    since_last_apply_seconds: Option<u64>,
    stalled: bool,
    stalled_reason: Option<String>,
}

/// How far past the window cap an open batch or a running apply may go before
/// it is called stalled. The cap is the *latest* a batch becomes due, so a
/// healthy apply never approaches this; the multiplier only keeps a slow but
/// working apply on a large workspace from reporting a false alarm.
const STALL_FACTOR: u32 = 30;

fn apply_health(state: &AppState) -> ApplyHealth {
    let cap = state.gate.window_cap();
    let stall_after = cap * STALL_FACTOR;

    let backlog_age = state.gate.backlog_age(std::time::Instant::now());
    let in_flight = state.gate.apply_in_flight_for();
    let since_last_apply = state.gate.since_last_apply();

    let mut stalled_reason = None;
    if let Some(age) = in_flight
        && age > stall_after
    {
        stalled_reason = Some(format!(
            "an index apply has been running for {}s (window cap {}s). Queries block on it; \
             the index is not advancing.",
            age.as_secs(),
            cap.as_secs_f64()
        ));
    } else if let Some(age) = backlog_age
        && age > stall_after
    {
        stalled_reason = Some(format!(
            "the watcher backlog has been open for {}s (window cap {}s) with no apply landing. \
             The index is behind the workspace.",
            age.as_secs(),
            cap.as_secs_f64()
        ));
    }

    ApplyHealth {
        backlog_age_seconds: backlog_age.map(|d| d.as_secs()),
        in_flight_seconds: in_flight.map(|d| d.as_secs()),
        since_last_apply_seconds: since_last_apply.map(|d| d.as_secs()),
        stalled: stalled_reason.is_some(),
        stalled_reason,
    }
}

/// Retarget the resident index at `root`, rebuilding the lexical + structural
/// tiers before returning, and answer with the new workspace's `server_status`.
/// This is what lets one long-lived server serve a git worktree without a
/// restart. `acknowledge=true` allows a root outside the server's home family.
/// `semantic` (true/false) opts the heavy embedding tier in or out for this root;
/// absent, it follows the server's `--semantic` default.
#[cfg(test)]
#[allow(dead_code)]
pub fn load(workspace: &Workspace, args: Option<JsonObject>) -> String {
    // Capture the clock up front so a *successful* load reports the whole rebuild
    // in durationMs, the same span a failure already reports.
    let started = Instant::now();
    // Failure meta reflects the pre-load state (or the unloaded global): the swap
    // only happens on success, where we answer with the new state's server_status.
    let (revision, generation) = workspace
        .current()
        .map_or((0, crate::state::current_generation()), |s| {
            (s.gate.revision(), s.generation)
        });
    let meta = Meta::since(revision, generation, started);
    let args = args.unwrap_or_default();
    let root = match args.get("root").and_then(Value::as_str) {
        // `trim` decides only whether the value is empty; the path is passed
        // through untrimmed, because on Unix a directory name may legally begin or
        // end with whitespace and `/repo ` must not silently select `/repo`.
        Some(root) if !root.trim().is_empty() => root.to_string(),
        _ => return fail("load requires a non-empty absolute 'root' path", &meta),
    };
    let acknowledge = args
        .get("acknowledge")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    // Tri-state: absent/null → the server default; an explicit boolean overrides.
    let semantic = match args.get("semantic") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(b)) => Some(*b),
        Some(other) => return fail(&format!("'semantic' must be a boolean, got {other}"), &meta),
    };
    match workspace.load(std::path::Path::new(&root), acknowledge, semantic) {
        Ok(state) => server_status_since(&state, started),
        Err(reason) => fail(&reason, &meta),
    }
}

/// Drop the current workspace and free its in-RAM index (and stop its watcher).
/// Idempotent: unloading when nothing is loaded still succeeds.
#[cfg(test)]
#[allow(dead_code)]
pub fn unload(workspace: &Workspace) -> String {
    // Use the generation the unload transition bumped to, captured under its lock,
    // not a fresh `current_generation()` a concurrent `load` could already have
    // advanced past.
    let generation = workspace.unload();
    ok(
        json!({ "root": Value::Null, "loaded": false }),
        &Meta::new(0, generation),
    )
}

/// `server_status` when no workspace is loaded. It still reports the fields that
/// are process-scoped rather than index-scoped — license, telemetry, and the
/// feedback block the server instructions point callers at — because those stay
/// live through the `Workspace` while the index is gone (and `send_feedback`
/// stays callable). The index-scoped blocks are simply absent.
pub fn server_status_unloaded(workspace: &Workspace, generation: u64) -> String {
    let data = json!({
        "version": env!("CARGO_PKG_VERSION"),
        "loaded": false,
        "root": Value::Null,
        "license": license::license_status(),
        "telemetry": { "enabled": workspace.telemetry().enabled() },
        "feedback": workspace.feedback().status_json(),
    });
    ok(data, &Meta::new(0, generation))
}

/// The answer an index-scoped tool (`find`, `sync`) gives when no workspace is
/// loaded: not a crash, a clear pointer to `load`.
pub fn unloaded(tool: &str, generation: u64) -> String {
    fail(
        &format!("no workspace is loaded; call load(root) before '{tool}'"),
        &Meta::new(0, generation),
    )
}

/// Multi-root sync shares one absolute deadline, including its freshness gate wait.
pub(crate) fn sync_deadline(
    state: &AppState,
    full: bool,
    deadline: Option<Instant>,
) -> Result<Value, String> {
    let mut flushed = 0;
    let mut drained = Vec::new();
    let keep = state.semantic.is_enabled();
    state.gate.flush_with_deadline(deadline, |paths| {
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Err("The sync deadline expired before this batch applied.".into());
        }
        flushed = paths.len();
        if keep {
            drained = paths.clone();
        }
        state.engine.apply_changes_deadline(paths, deadline)
    })?;
    if full {
        state.semantic.require_full_reconcile();
        state.gate.rebuild_with_deadline(deadline, || {
            #[cfg(test)]
            if let Some(hook) = state.full_sync_rebuild_hook.lock().unwrap().clone() {
                hook();
            }
            state.engine.refresh_files_deadline(deadline)?;
            state.engine.trigger_fff_rescan();
            Ok(())
        })?;
        // A warmer can consume the preliminary request while the walk runs.
        // Publish another request against the membership that now exists.
        state.semantic.require_full_reconcile();
    }
    if let Some(engine) = state.semantic.get() {
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            state.semantic.defer(&drained);
            return Err(
                "The sync deadline expired before semantic updates. Retry this root.".into(),
            );
        }
        // Reconcile is cancellable between files and batches and retains recoverable vectors.
        engine.reconcile(
            state.engine.files().as_slice(),
            &|| deadline.is_some_and(|deadline| Instant::now() >= deadline),
            scout_core::pool::Work::Interactive,
        );
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            state.semantic.defer(&drained);
            state.semantic.require_full_reconcile();
            return Err("Semantic sync stopped at its deadline. Retry this root.".into());
        }
    } else if keep {
        state.semantic.defer(&drained);
    }
    Ok(
        json!({"flushed":flushed,"rescanned":full,"indexRevision":state.gate.revision(),"pending":state.gate.pending_changes()}),
    )
}

/// `send_feedback`: report a gap to the scout developers as a public GitHub issue.
///
/// The arguments are parsed before the service is consulted, so a malformed call is answered the
/// same way in every build: a dev build bakes no endpoint, and a caller that omitted `category`
/// should still be told that, not only that the tool is off.
/// Report a gap to the developers. Takes the feedback handle directly rather
/// than an `AppState`: it uses only its feedback client and product facts, so it
/// answers at workspace scope whether or not an index is loaded. `index_revision`
/// is the loaded index's revision, or 0 when unloaded.
pub fn send_feedback(
    feedback: &Feedback,
    telemetry: &crate::telemetry::Telemetry,
    index_revision: u64,
    generation: u64,
    args: Option<JsonObject>,
) -> String {
    let meta = Meta::new(index_revision, generation);
    let input = match parse_feedback_input(&args) {
        Ok(input) => input,
        Err(e) => return fail(&e, &meta),
    };
    let retry_id = match arg(&args, "reportId") {
        Some(Value::String(id)) => Some(id.clone()),
        None | Some(Value::Null) => None,
        Some(_) => return fail("'reportId' must be a string", &meta),
    };
    let outcome = match retry_id {
        Some(id) => feedback.send_with_id(input, Some(&id)),
        None => feedback.send(input),
    };

    // Mirror the reportId into telemetry so the report can be traced back to its session from the
    // logs (the reportId->session mapping otherwise lives only in the feedback datastore). Emit for
    // any outcome that carries a reportId - every one that reached, or may have reached, the worker
    // (a lost response after storage looks like a timeout/network failure here). Refused and
    // Disabled carry no id: nothing was sent, so there is nothing to trace. The id is a fresh GUID
    // (feedback::Feedback::send), so it is always GUID-shaped for the worker's validator.
    if let Some(report_id) = feedback_report_id(&outcome)
        && feedback.try_mark_submitted(report_id)
    {
        telemetry.record_feedback_submitted(report_id);
    }

    render_feedback(outcome, feedback, &meta)
}

/// The id under which a report may exist on the server, or `None` when nothing was sent.
fn feedback_report_id(outcome: &Outcome) -> Option<&str> {
    match outcome {
        Outcome::Sent { report_id, .. } | Outcome::NotSent { report_id, .. } => Some(report_id),
        Outcome::Refused { .. } | Outcome::Disabled { .. } => None,
    }
}

/// The keys the schema advertises, in the order it lists them.
const FEEDBACK_ARGS: &[&str] = &[
    "reportId",
    "category",
    "message",
    "relatedTool",
    "harness",
    "model",
    "otherMcpServers",
];

fn parse_feedback_input(args: &Option<JsonObject>) -> Result<feedback::Input, String> {
    // The schema says `additionalProperties: false`, and a caller that does not prevalidate takes
    // the server at its word. Silently dropping `related_tool` would publish a report missing the
    // context the agent meant to send, and nothing in the answer would say so.
    if let Some(map) = args {
        for key in map.keys() {
            if !FEEDBACK_ARGS.contains(&key.as_str()) {
                return Err(format!(
                    "'send_feedback' does not accept '{key}'. It accepts: {}",
                    FEEDBACK_ARGS.join(", ")
                ));
            }
        }
    }
    // Required arguments are checked imperatively, as `parse_find_params` checks `query`.
    match arg(args, "category") {
        Some(Value::String(_)) => {}
        Some(Value::Null) | None => return Err("'category' is required".into()),
        Some(other) => return Err(format!("'category' must be a string, got {other}")),
    }
    // `enum_arg` rejects rather than guesses: an enum the server advertises is an
    // enum the server enforces.
    let category = enum_arg(args, "category", FEEDBACK_CATEGORIES, "")?;

    let message = match arg(args, "message") {
        Some(Value::String(s)) if !s.trim().is_empty() => s.clone(),
        Some(Value::String(_)) => return Err("'message' must not be empty".into()),
        Some(Value::Null) | None => return Err("'message' is required".into()),
        Some(other) => return Err(format!("'message' must be a string, got {other}")),
    };

    Ok(feedback::Input {
        category,
        message,
        related_tool: opt_str_arg(args, "relatedTool")?,
        harness: opt_str_arg(args, "harness")?,
        model: opt_str_arg(args, "model")?,
        other_mcp_servers: str_array_arg(args, "otherMcpServers")?,
    })
}

/// The authored fields exactly as published, so the user sees in the conversation what left the
/// machine. Never the install id or the session id: this envelope enters the transcript.
fn feedback_report_json(report: &feedback::Report) -> Value {
    json!({
        "category": report.category,
        "message": report.message,
        "relatedTool": report.related_tool,
        "harness": report.harness,
        "model": report.model,
        "otherMcpServers": report.other_mcp_servers,
    })
}

fn feedback_product_json() -> Value {
    let facts = feedback::facts();
    json!({
        "product": facts.product,
        "productVersion": facts.product_version,
        "os": facts.os,
        "arch": facts.arch,
        "runtime": facts.runtime,
    })
}

fn sent_next_steps(status: &str) -> Vec<&'static str> {
    match status {
        sent::FILED => vec!["Show the user the issue URL; the report is public there."],
        sent::DUPLICATE => vec![
            "Show the user the issue URL; the same report was already filed and this one was added as a comment.",
        ],
        sent::QUEUED => vec![
            "Tell the user the report is stored and will be filed later; give them the reportId.",
        ],
        _ => vec![
            "Tell the user the report reached the server but could not be published, and give them the reportId.",
        ],
    }
}

fn refused_next_steps(reason: &str) -> Vec<&'static str> {
    match reason {
        refusal::RETRY_EXPIRED => {
            vec!["This report can no longer be retried safely. Do not submit it under a new ID."]
        }
        refusal::SESSION_QUOTA => {
            vec!["This session sent its reports; a new server session gets a new allowance."]
        }
        refusal::RATE_LIMITED => vec!["Wait for retryAfterSeconds, then call send_feedback again."],
        refusal::REJECTED => {
            vec!["Do not retry; report this refusal, it points at a product defect."]
        }
        refusal::INVALID => vec!["Fix the named field, then call send_feedback again."],
        _ => vec![
            "Rewrite the named field in abstract words, without files, secrets, stack traces, or code, then call send_feedback again.",
        ],
    }
}

fn render_feedback(outcome: Outcome, service: &Feedback, meta: &Meta) -> String {
    match outcome {
        Outcome::Disabled { reason } => fail_with_data(
            json!({ "feedback": service.status_json() }),
            &format!(
                "send_feedback is disabled ({reason}): {}",
                feedback::describe(reason).unwrap_or("the tool sends nothing.")
            ),
            meta,
        ),
        Outcome::Refused {
            reason,
            field,
            detail,
            retry_after_seconds,
        } => {
            let error = match &field {
                Some(f) => format!("{f}: {detail}"),
                None => detail.clone(),
            };
            fail_with_data(
                json!({
                    "refused": {
                        "reason": reason,
                        "field": field,
                        "detail": detail,
                        "retryAfterSeconds": retry_after_seconds,
                    },
                    "remainingThisSession": service.remaining_this_session(),
                    "hints": { "nextSteps": refused_next_steps(&reason) },
                }),
                &error,
                meta,
            )
        }
        Outcome::Sent {
            report_id,
            status,
            issue_url,
            report,
        } => {
            let data = json!({
                "status": status,
                "reportId": report_id,
                "issueUrl": issue_url,
                "report": feedback_report_json(&report),
                "product": feedback_product_json(),
                "remainingThisSession": service.remaining_this_session(),
                "hints": { "nextSteps": sent_next_steps(status) },
            });
            if status == sent::FAILED {
                // Stored, but the worker could not publish it. Saying "queued" would promise the
                // user an issue that no retry will produce.
                return fail_with_data(
                    data,
                    "The server stored the report but could not publish it; an operator has to look at it. It is not queued.",
                    meta,
                );
            }
            ok(data, meta)
        }
        Outcome::NotSent {
            report_id,
            cause,
            http_status,
            report,
        } => {
            // An answer that confirms nothing is not an answer that the report is gone. The status
            // a client switches on has to agree with the cause beside it, and the hint must not
            // invite a resend that publishes the report a second time.
            let error = "The server did not confirm the report. Retry with this reportId and the same authored fields in this server session.";
            let next_step = "The report may already be public. Retry with this reportId and the same authored fields in this server session.";
            fail_with_data(
                json!({
                    "status": "unconfirmed",
                    "reportId": report_id,
                    "cause": cause,
                    "httpStatus": http_status,
                    "report": feedback_report_json(&report),
                    "product": feedback_product_json(),
                    "remainingThisSession": service.remaining_this_session(),
                    "hints": { "nextSteps": [next_step] },
                }),
                error,
                meta,
            )
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn page_identity_tracks_each_edit_stamp_component() {
        let stamp = super::continuation::IndexStamp {
            revision: 1,
            applied_batches: 2,
            offered: 3,
        };
        let first = super::page_identity(1, stamp, "strictContent", None);
        assert_eq!(first, super::page_identity(1, stamp, "strictContent", None));
        assert_ne!(first, super::page_identity(2, stamp, "strictContent", None));
        assert_ne!(
            first,
            super::page_identity(
                1,
                super::continuation::IndexStamp {
                    revision: 2,
                    ..stamp
                },
                "strictContent",
                None,
            )
        );
        assert_ne!(
            first,
            super::page_identity(
                1,
                super::continuation::IndexStamp {
                    applied_batches: 3,
                    ..stamp
                },
                "strictContent",
                None,
            )
        );
        assert_ne!(
            first,
            super::page_identity(
                1,
                super::continuation::IndexStamp {
                    offered: 4,
                    ..stamp
                },
                "strictContent",
                None,
            )
        );
    }

    use super::*;
    use crate::paging::paging_json;

    /// A token resumes *after* the scanned prefix, so a leg that held matches
    /// back has put them out of reach of every later leg.
    #[test]
    fn a_leg_that_held_matches_back_did_not_return_all_it_found() {
        // Everything it found fits in the page: resumable.
        assert!(returned_all_it_found(&paging_json(0, 50, 3, false, 3)));
        assert!(returned_all_it_found(&paging_json(0, 50, 0, false, 0)));

        // take cut the page short - the rest are in the prefix a resume skips.
        assert!(!returned_all_it_found(&paging_json(0, 1, 3, false, 1)));

        // A floored total is a lower bound, so "returned them all" is unknowable.
        assert!(!returned_all_it_found(&paging_json(0, 50, 3, true, 3)));
    }

    /// An answer that confirms nothing must not read as an answer that the report is gone: the
    /// status a client switches on, the sentence a user reads, and the hint the agent follows all
    /// have to say the same thing, or the agent resends a report the worker may already hold.
    #[test]
    fn an_unconfirmed_delivery_directs_a_safe_retry() {
        let service = Feedback::disabled(crate::feedback::reasons::NO_ENDPOINT);
        let meta = Meta::new(0, 1);
        let report = feedback::Report {
            category: "praise".into(),
            message: "no search mode returns callers of a symbol".into(),
            related_tool: None,
            harness: None,
            model: None,
            other_mcp_servers: Vec::new(),
        };

        let unconfirmed: Value = serde_json::from_str(&render_feedback(
            Outcome::NotSent {
                report_id: "11111111-1111-1111-1111-111111111111".into(),
                cause: not_sent::UNCONFIRMED,
                http_status: Some(200),
                report: report.clone(),
            },
            &service,
            &meta,
        ))
        .unwrap();
        assert_eq!(unconfirmed["success"], false);
        assert_eq!(unconfirmed["data"]["status"], "unconfirmed");
        assert_eq!(unconfirmed["data"]["cause"], not_sent::UNCONFIRMED);
        let hint = unconfirmed["data"]["hints"]["nextSteps"][0]
            .as_str()
            .unwrap();
        assert!(hint.contains("Retry with this reportId"), "{hint}");
        assert!(
            !unconfirmed["error"]
                .as_str()
                .unwrap()
                .contains("nothing is stored"),
            "an unconfirmed delivery must not claim the report is gone"
        );

        // A real transport failure still says exactly that.
        let not_sent_env: Value = serde_json::from_str(&render_feedback(
            Outcome::NotSent {
                report_id: "11111111-1111-1111-1111-111111111111".into(),
                cause: not_sent::NETWORK,
                http_status: None,
                report,
            },
            &service,
            &meta,
        ))
        .unwrap();
        assert_eq!(not_sent_env["data"]["status"], "unconfirmed");
        assert!(
            not_sent_env["error"]
                .as_str()
                .unwrap()
                .contains("did not confirm"),
            "a failure before storage says so"
        );
    }

    fn args(pairs: &[(&str, serde_json::Value)]) -> Option<JsonObject> {
        let mut o = JsonObject::new();
        o.insert("query".into(), json!("needle"));
        for (k, v) in pairs {
            o.insert((*k).to_string(), v.clone());
        }
        Some(o)
    }

    #[test]
    fn fuzzy_candidate_pages_share_one_deadline() {
        let params = parse_find_params(&args(&[])).unwrap();
        let scope = ScopeFilter::build(&params).unwrap();
        let mut calls = 0;
        let (hits, partial, capped) =
            collect_fuzzy_content_pages(&scope, 1, 100, 10, |_, _, remaining| {
                calls += 1;
                assert!(remaining <= 10);
                std::thread::sleep(Duration::from_millis(15));
                scout_lexical::FuzzyPage {
                    hits: Vec::new(),
                    index_partial: false,
                    total_matched: 100,
                    next_offset: Some(1),
                }
            });
        assert_eq!(
            calls, 1,
            "the next backend page must not receive a fresh budget"
        );
        assert!(hits.is_empty());
        assert!(!partial);
        assert!(capped);
    }

    #[test]
    fn unlimited_fuzzy_pages_retain_the_candidate_cap() {
        let params = parse_find_params(&args(&[])).unwrap();
        let scope = ScopeFilter::build(&params).unwrap();
        let mut calls = 0;
        let (_, partial, capped) =
            collect_fuzzy_content_pages(&scope, 1, 2, 0, |offset, _, remaining| {
                calls += 1;
                assert_eq!(remaining, 0);
                scout_lexical::FuzzyPage {
                    hits: Vec::new(),
                    index_partial: false,
                    total_matched: 100,
                    next_offset: Some(offset + 1),
                }
            });
        assert_eq!(calls, 2);
        assert!(!partial);
        assert!(capped);
    }

    fn frozen_watcher_state(root: &std::path::Path) -> AppState {
        let mut state = AppState::build(
            root,
            crate::telemetry::Telemetry::init(true),
            crate::feedback::Feedback::disabled(crate::feedback::reasons::NO_ENDPOINT),
            Some(false),
            false,
            &crate::cli_limits::CliLimits::default(),
        )
        .unwrap();
        state.pause_watcher_delivery();
        state
    }

    #[test]
    fn live_pages_detect_same_size_edits_before_watcher_delivery() {
        let _lexical = crate::lexical_test_guard();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "fn absent() {}\n").unwrap();
        for name in ["b.rs", "c.rs"] {
            std::fs::write(dir.path().join(name), "fn needle() {}\n").unwrap();
        }
        let state = frozen_watcher_state(dir.path());
        let stamp = current_stamp(&state);
        for (target, mode, query) in [
            ("content", "literal", "needle"),
            ("content", "word", "needle"),
            ("content", "regex", "needle.*"),
            ("symbols", "auto", "needle"),
            ("structural", "auto", "fn needle() { $$$ }"),
        ] {
            std::fs::write(dir.path().join("a.rs"), "fn absent() {}\n").unwrap();
            let call = |skip, take| -> Value {
                serde_json::from_str(&find(
                    &state,
                    args(&[
                        ("query", json!(query)),
                        ("target", json!(target)),
                        ("match", json!(mode)),
                        ("skip", json!(skip)),
                        ("take", json!(take)),
                    ]),
                ))
                .unwrap()
            };
            let first = call(0, 1);
            assert_eq!(first["success"], true, "{first}");
            let id = &first["meta"]["pageIdentity"];
            assert!(id.is_string(), "{first}");
            assert_eq!(*id, call(1, 2)["meta"]["pageIdentity"], "{target}");
            let path = dir.path().join("a.rs");
            let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
            std::fs::write(&path, "fn needle() {}\n").unwrap();
            std::fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_times(std::fs::FileTimes::new().set_modified(modified))
                .unwrap();
            let edited = call(1, 2);
            assert_eq!(edited["success"], true, "{edited}");
            assert_ne!(*id, edited["meta"]["pageIdentity"], "{target}: {edited}");
            assert_eq!(current_stamp(&state), stamp);
        }
    }

    #[test]
    fn strict_resume_rechecks_the_prefix_without_watcher_events() {
        let _lexical = crate::lexical_test_guard();
        use scout_core::scan::{ScanFingerprint, file_fingerprint, read_scannable};
        let dir = tempfile::tempdir().unwrap();
        for name in ["a.rs", "b.rs", "c.rs"] {
            std::fs::write(dir.path().join(name), "fn needle() {}\n").unwrap();
        }
        let state = frozen_watcher_state(dir.path());
        let stamp = current_stamp(&state);
        let identity = continuation::ScanIdentity {
            session: &state.session,
            target: "content",
            route: "strictContent",
            query: "needle",
            match_mode: "literal",
            case: "auto",
            path_prefix: None,
            globs: &[],
            languages: &[],
        };
        let mut prefix = ScanFingerprint::default();
        prefix.push(file_fingerprint(
            "a.rs",
            &read_scannable(&dir.path().join("a.rs")),
        ));
        let token = continuation::encode(&identity, stamp, "b.rs", &prefix.finish());
        let call = || -> Value {
            serde_json::from_str(&find(
                &state,
                args(&[
                    ("target", json!("content")),
                    ("match", json!("literal")),
                    ("continuationToken", json!(token)),
                ]),
            ))
            .unwrap()
        };
        let unchanged = call();
        assert_eq!(unchanged["success"], true, "{unchanged}");
        assert_eq!(unchanged["data"]["matches"].as_array().unwrap().len(), 2);
        std::fs::write(dir.path().join("a.rs"), "fn absent() {}\n").unwrap();
        let edited = call();
        assert_eq!(current_stamp(&state), stamp);
        assert_eq!(edited["success"], false, "{edited}");
        assert!(
            edited["error"]
                .as_str()
                .unwrap()
                .contains("earlier scan prefix changed")
        );
    }

    #[test]
    fn offset_identity_changes_when_semantic_warmup_changes_the_route() {
        let _lexical = crate::lexical_test_guard();
        let dir = tempfile::tempdir().unwrap();
        for name in ["a.rs", "b.rs", "c.rs"] {
            std::fs::write(dir.path().join(name), "fn needle() {}\n").unwrap();
        }
        let state = frozen_watcher_state(dir.path());
        let engine = std::sync::Arc::new(scout_semantic::SemanticEngine::with_embedder(
            dir.path(),
            &dir.path().join(".vectors"),
            Box::new(scout_retrieval::FakeEmbedder::new(8)),
            Box::new(scout_retrieval::LineWindowChunker::new(40, 10)),
            "fake",
        ));
        state.semantic.install(std::sync::Arc::clone(&engine));
        let query = |skip| {
            let value: Value = serde_json::from_str(&find(
                &state,
                args(&[
                    ("target", json!("semantic")),
                    ("take", json!(1)),
                    ("skip", json!(skip)),
                ]),
            ))
            .unwrap();
            assert_eq!(value["success"], true, "{value}");
            assert!(value["meta"]["pageIdentity"].is_string(), "{value}");
            value
        };
        let lexical = query(0);
        engine.reconcile(
            &state.engine.files(),
            &|| false,
            scout_core::pool::Work::Interactive,
        );
        engine.mark_warm();
        state.semantic.mark_ready();
        let semantic = query(1);
        let cached: Value = serde_json::from_str(&find(
            &state,
            args(&[
                ("target", json!("semantic")),
                ("take", json!(1)),
                (
                    "continuationToken",
                    lexical["data"]["continuationToken"].clone(),
                ),
            ]),
        ))
        .unwrap();
        assert_eq!(cached["success"], true, "{cached}");
        assert_eq!(
            cached["meta"]["pageIdentity"],
            lexical["meta"]["pageIdentity"]
        );
        assert_eq!(cached["data"]["route"], lexical["data"]["route"]);
        assert_eq!(
            lexical["meta"]["indexRevision"],
            semantic["meta"]["indexRevision"]
        );
        assert_ne!(
            lexical["meta"]["pageIdentity"],
            semantic["meta"]["pageIdentity"]
        );
        assert_eq!(
            semantic["meta"]["pageIdentity"],
            query(2)["meta"]["pageIdentity"]
        );
    }

    /// The telemetry route report describes the answer the caller was given.
    ///
    /// The event's ten fields are mapped by hand from locals that mostly come in
    /// requested/resolved pairs of the same alphabet, so a transposed pair — the
    /// resolved target reported as the requested one — would type-check, pass
    /// every schema check, and quietly report that nobody uses `auto`. The
    /// envelope is the reference: what `data.route` echoes is what the caller
    /// actually got, so the event has to agree with it field for field.
    #[test]
    fn the_route_reported_to_telemetry_is_the_one_in_the_envelope() {
        let _lexical = crate::lexical_test_guard();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("keep.rs"), "fn needle() {}\n").unwrap();

        let posts = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured = std::sync::Arc::clone(&posts);
        let state_dir = tempfile::tempdir().unwrap();
        let telemetry = crate::telemetry::Telemetry::init_with(
            Some("http://localhost/test".into()),
            false,
            Some(state_dir.path().to_path_buf()),
            Box::new(move |_endpoint, body| {
                captured.lock().unwrap().push(body.to_string());
                Ok(())
            }),
        );
        let state = AppState::build(
            dir.path(),
            telemetry.clone(),
            crate::feedback::Feedback::disabled(crate::feedback::reasons::NO_ENDPOINT),
            Some(false),
            false,
            &crate::cli_limits::CliLimits::default(),
        )
        .unwrap();

        // Two calls with different shapes, so a mapping that happens to be right
        // for one route is not mistaken for a correct one. The first states a
        // strict mode (requested and resolved agree); the second states nothing
        // and lets `auto` route an identifier to the symbol outline, where the
        // resolved pair differs from the requested one in both fields.
        let envelopes = [
            find(&state, args(&[("match", json!("literal"))])),
            find(&state, args(&[("query", json!("needle"))])),
        ];
        telemetry.flush_and_shutdown();

        let bodies = posts.lock().unwrap();
        let batch: Value =
            serde_json::from_str(bodies.last().expect("a batch was posted")).unwrap();
        let events: Vec<&Value> = batch["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["type"] == "find_route")
            .collect();
        assert_eq!(events.len(), 2, "one event per successful find");

        for (envelope, event) in envelopes.iter().zip(events) {
            let env: Value = serde_json::from_str(envelope).unwrap();
            assert_eq!(env["success"], true);
            let route = &env["data"]["route"];
            assert_eq!(event["resolvedTarget"], route["target"]);
            assert_eq!(event["resolvedMatch"], route["match"]);
            assert_eq!(event["tier"], route["tier"]);
            assert_eq!(event["exhaustive"], env["data"]["exhaustive"]);
            assert_eq!(event["partial"], env["meta"]["partial"]);
            assert_eq!(event["degraded"], !env["meta"]["degraded"].is_null());
            assert_eq!(
                event["hasMatches"],
                !env["data"]["matches"].as_array().unwrap().is_empty()
            );
        }
    }

    // The shared `args` helper seeds a `query` key for find tests, which send_feedback rejects.
    fn feedback_args(pairs: &[(&str, serde_json::Value)]) -> Option<JsonObject> {
        let mut o = JsonObject::new();
        for (k, v) in pairs {
            o.insert((*k).to_string(), v.clone());
        }
        Some(o)
    }

    /// send_feedback mirrors a report's id into telemetry whenever the id may exist on the server,
    /// so a public reportId can be traced back to its session from the logs alone.
    ///
    /// The .NET rule is the reference: emit for every outcome that carries a reportId - Sent (even
    /// the stored-but-unpublished `failed` status) and NotSent (a lost response after storage looks
    /// like a network or unconfirmed failure here) - and for nothing else. The emitted id is the
    /// one the tool result shows the user, and the worker validates it as a GUID.
    #[test]
    fn send_feedback_emits_feedback_submitted_only_for_outcomes_that_carry_a_report_id() {
        use crate::feedback::client::Transport;

        let guid = "11111111-1111-1111-1111-111111111111";
        let session = "22222222-2222-2222-2222-222222222222";

        // Each case is a poster answer that produces an outcome carrying a reportId: a filed
        // report, a stored-but-unpublished one, an unconfirmed 2xx, and a lost network response.
        type Answer = Result<(u16, String), Transport>;
        type Case = (&'static str, fn() -> Answer);
        let cases: [Case; 4] = [
            ("filed", || {
                Ok((
                    200,
                    r#"{"status":"filed","issueUrl":"https://example/i/1"}"#.into(),
                ))
            }),
            ("stored-but-unpublished", || {
                Ok((502, r#"{"status":"failed"}"#.into()))
            }),
            ("unconfirmed", || Ok((200, "{}".into()))),
            ("network", || Err(Transport::Network)),
        ];

        for (label, answer) in cases {
            let state_dir = tempfile::tempdir().unwrap();
            let captured = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let sink = std::sync::Arc::clone(&captured);
            let telemetry = crate::telemetry::Telemetry::init_with(
                Some("http://localhost/test".into()),
                false,
                Some(state_dir.path().to_path_buf()),
                Box::new(move |_endpoint, body| {
                    sink.lock().unwrap().push(body.to_string());
                    Ok(())
                }),
            );
            let feedback = Feedback::init_with(
                Ok("https://feedback.example/v1".into()),
                Ok(guid.into()),
                session.into(),
                Box::new(move |_e, _b| answer()),
            );

            let args = feedback_args(&[
                ("category", json!("praise")),
                (
                    "message",
                    json!("no search mode returns callers of a symbol"),
                ),
            ]);
            let envelope = send_feedback(&feedback, &telemetry, 0, 1, args);
            telemetry.flush_and_shutdown();

            let env: Value = serde_json::from_str(&envelope).unwrap();
            let bodies = captured.lock().unwrap();
            let events: Vec<Value> = bodies
                .iter()
                .flat_map(|b| {
                    serde_json::from_str::<Value>(b).unwrap()["events"]
                        .as_array()
                        .unwrap()
                        .clone()
                })
                .filter(|e| e["type"] == "feedback_submitted")
                .collect();

            assert_eq!(events.len(), 1, "{label}: exactly one feedback_submitted");
            // The emitted id is the same one the tool result shows the user.
            let shown = env["data"]["reportId"].as_str().unwrap();
            assert_eq!(events[0]["reportId"], shown, "{label}");
        }
    }

    #[test]
    fn empty_or_invalid_retry_ids_never_become_new_reports() {
        let service = Feedback::init_with(
            Ok("https://feedback.example/v1".into()),
            Ok("11111111-1111-1111-1111-111111111111".into()),
            "22222222-2222-2222-2222-222222222222".into(),
            Box::new(|_, _| panic!("an invalid retry ID must never post")),
        );
        let telemetry = crate::telemetry::Telemetry::init(true);
        for id in ["", " ", "invalid"] {
            let result: Value = serde_json::from_str(&send_feedback(
                &service,
                &telemetry,
                0,
                0,
                feedback_args(&[
                    ("category", json!("error")),
                    ("message", json!("search failed")),
                    ("reportId", json!(id)),
                ]),
            ))
            .unwrap();
            assert_eq!(result["success"], false);
            assert_eq!(result["data"]["refused"]["field"], "reportId");
            assert!(result["data"]["reportId"].is_null());
            assert_eq!(service.remaining_this_session(), 5);
        }
        let hints = refused_next_steps(refusal::RETRY_EXPIRED);
        assert_eq!(
            hints,
            vec!["This report can no longer be retried safely. Do not submit it under a new ID."]
        );
    }

    #[test]
    fn send_feedback_emits_nothing_when_no_report_id_exists() {
        let session = "22222222-2222-2222-2222-222222222222";
        let guid = "11111111-1111-1111-1111-111111111111";

        // Two no-id outcomes: a scrubbed message is refused, and a disabled channel sends nothing.
        let refused = Feedback::init_with(
            Ok("https://feedback.example/v1".into()),
            Ok(guid.into()),
            session.into(),
            Box::new(|_, _| {
                Ok((
                    200,
                    r#"{"status":"filed","issueUrl":"https://example/i/1"}"#.into(),
                ))
            }),
        );
        let disabled = Feedback::disabled(crate::feedback::reasons::NO_ENDPOINT);

        for (label, feedback, args) in [
            (
                "refused",
                &refused,
                // A path in the message trips the scrubber before anything is sent.
                feedback_args(&[
                    ("category", json!("error")),
                    (
                        "message",
                        json!("the crash is in src/server/tools.rs every run"),
                    ),
                ]),
            ),
            (
                "disabled",
                &disabled,
                feedback_args(&[
                    ("category", json!("praise")),
                    (
                        "message",
                        json!("no search mode returns callers of a symbol"),
                    ),
                ]),
            ),
        ] {
            let state_dir = tempfile::tempdir().unwrap();
            let captured = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let sink = std::sync::Arc::clone(&captured);
            let telemetry = crate::telemetry::Telemetry::init_with(
                Some("http://localhost/test".into()),
                false,
                Some(state_dir.path().to_path_buf()),
                Box::new(move |_endpoint, body| {
                    sink.lock().unwrap().push(body.to_string());
                    Ok(())
                }),
            );

            let envelope = send_feedback(feedback, &telemetry, 0, 1, args);
            telemetry.flush_and_shutdown();

            let env: Value = serde_json::from_str(&envelope).unwrap();
            assert_eq!(env["success"], false, "{label} is not a success");
            let any_feedback = captured.lock().unwrap().iter().any(|b| {
                serde_json::from_str::<Value>(b).unwrap()["events"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|e| e["type"] == "feedback_submitted")
            });
            assert!(!any_feedback, "{label}: no reportId, so no telemetry trace");
        }
    }

    /// The server must reject a value it does not implement rather than read it
    /// as `auto`.
    ///
    /// The realistic case is not obvious garbage: `text` is a reasonable guess
    /// at what `content` is called, and it used to return a ranked top-N
    /// semantic search to a caller who asked for an exhaustive literal one
    ///. Nothing in the response said so — `exhaustive: false` reads
    /// as "the budget was hit", not "your request was not honored".
    #[test]
    fn an_unimplemented_enum_value_is_an_error_not_a_silent_auto() {
        let err = parse_find_params(&args(&[("target", json!("text"))])).unwrap_err();
        assert!(err.contains("'target' must be one of"), "{err}");
        assert!(
            err.contains("content"),
            "the message names the real one: {err}"
        );
        assert!(err.contains("got 'text'"), "and what was sent: {err}");

        for (key, bad) in [
            ("target", "zzzbogus"),
            ("match", "exact"),
            ("case", "lower"),
            ("pathStyle", "abolute"),
        ] {
            let err = parse_find_params(&args(&[(key, json!(bad))])).unwrap_err();
            assert!(err.starts_with(&format!("'{key}' must be one of")), "{err}");
        }
    }

    /// Every advertised value keeps working, and an omitted one still defaults.
    #[test]
    fn every_advertised_value_is_accepted() {
        for target in TARGETS {
            let p = parse_find_params(&args(&[("target", json!(target))])).unwrap();
            assert_eq!(&p.target, target);
        }
        for mode in MATCH_MODES {
            let p = parse_find_params(&args(&[("match", json!(mode))])).unwrap();
            assert_eq!(&p.match_mode, mode);
        }
        for case in CASES {
            let p = parse_find_params(&args(&[("case", json!(case))])).unwrap();
            assert_eq!(&p.case, case);
        }
        let defaults = parse_find_params(&args(&[])).unwrap();
        assert_eq!(defaults.target, "auto");
        assert_eq!(defaults.match_mode, "auto");
        assert_eq!(defaults.case, "auto");
        assert!(!defaults.path_style_absolute);
    }

    /// Case folds, and the canonical lowercase form reaches the router.
    ///
    /// `pathStyle` was already folded before this validation existed, so
    /// rejecting `"Absolute"` would have been a regression rather than a fix.
    /// The other three were matched case-sensitively, which meant a capitalized
    /// value fell through to `auto` — so folding them makes a request work that
    /// used to be quietly mis-routed.
    #[test]
    fn a_capitalized_value_is_folded_rather_than_mis_routed() {
        let p = parse_find_params(&args(&[
            ("target", json!("Files")),
            ("match", json!("LITERAL")),
            ("case", json!("Sensitive")),
            ("pathStyle", json!("Absolute")),
        ]))
        .unwrap();
        // The router matches these case-sensitively, so the canonical form is
        // what makes the request take effect at all.
        assert_eq!(p.target, "files");
        assert_eq!(p.match_mode, "literal");
        assert_eq!(p.case, "sensitive");
        assert!(p.path_style_absolute);
    }

    /// The accepted values and the advertised ones cannot drift.
    ///
    /// `schemas.rs` keeps its schema hand-authored to match the design doc byte
    /// for byte, so the two lists are genuinely separate copies. Advertising an
    /// `enum` and then accepting something else is the whole defect of #288, and
    /// it would come back the moment one side gained a value the other did not.
    #[test]
    fn the_accepted_values_match_the_advertised_schema() {
        let feedback_tool = crate::schemas::send_feedback_tool();
        // The schema object sorts its keys, so compare the sets rather than the order.
        let mut advertised: Vec<String> = feedback_tool.input_schema["properties"]
            .as_object()
            .expect("send_feedback advertises properties")
            .keys()
            .cloned()
            .collect();
        advertised.sort();
        let mut accepted: Vec<String> = FEEDBACK_ARGS.iter().map(|a| (*a).to_string()).collect();
        // The MCP boundary validates and removes the shared presentation argument.
        accepted.push("responseDetail".to_string());
        accepted.sort();
        assert_eq!(
            advertised, accepted,
            "send_feedback accepts a different set of arguments than it advertises"
        );
        assert_eq!(
            feedback_tool.input_schema["properties"]["category"]["enum"],
            serde_json::json!(FEEDBACK_CATEGORIES),
            "send_feedback advertises a category enum it does not enforce"
        );

        let tool = crate::schemas::find_tool();
        let props = &tool.input_schema["properties"];
        for (key, accepted) in [
            ("target", TARGETS),
            ("match", MATCH_MODES),
            ("case", CASES),
            ("pathStyle", PATH_STYLES),
        ] {
            let advertised: Vec<&str> = props[key]["enum"]
                .as_array()
                .unwrap_or_else(|| panic!("{key} advertises no enum"))
                .iter()
                .map(|v| v.as_str().expect("enum values are strings"))
                .collect();
            assert_eq!(
                advertised, accepted,
                "{key}: the schema advertises one set and the server accepts another"
            );
        }
    }
}
