//! `changed_symbols` — the review primitive (review-primitives.md FR1): given the
//! changed line ranges of a diff, return the **declarations that contain them**.
//!
//! Scout ships FR1 over `scout-structural`'s `declarations_reviewed`/`touched_indices`.
//! It takes explicit hunks with each side's full
//! file text supplied inline (so it works with no git repo). Classification is a
//! property of a declaration **across the two sides**: a declaration is `added`
//! only when it is absent from the *other side's whole file*, `removed` for the
//! mirror, and `unknown` otherwise — so inserting lines into an existing function
//! reads as a change to it, not as a new function. Scout emits `added`/`removed`/
//! `unknown` only — never `body-only`/`signature-changed`, which need a compiler —
//! and carries no stable symbol key. Blast radius is gated on the future LSP tier
//! (FR2); this answers FR1 only.

use crate::chunker::{is_generated, is_vendored};
use crate::envelope::{Meta, fail, ok};
use crate::workspace::Workspace;
use rmcp::model::JsonObject;
use scout_structural::{
    Declaration, LineRange, addressable_ancestor_of, declarations_of_within, line_spans,
    qualified_names, touched_indices,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::rc::Rc;
use std::time::{Duration, Instant};

/// When no workspace is loaded there is no config to read the page cap from; match
/// the config default (`scout-core` `default_take_max`).
const DEFAULT_TAKE_MAX: usize = 200;

/// Per-snapshot parse budget. A mislabeled large payload (non-matching content at a
/// supported extension) can take tree-sitter tens of seconds; valid source of the same
/// size parses in milliseconds. Bounding each snapshot keeps one call from stalling the
/// server, as `find` bounds its own structural parse (review round-8 #1).
const PARSE_DEADLINE: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Side {
    Before,
    After,
}

/// One side of one hunk as the caller supplied it. The documented input repeats the
/// full file text in every hunk of a file, so the text is interned (`Rc`): a file
/// with a hundred hunks shares one allocation instead of a hundred (review round-4 #3).
struct SideInput {
    path: String,
    text: Rc<str>,
    /// The changed lines on this side, or `None` when this side is supplied only to
    /// declare the file existed here (so an insertion resolves against it).
    range: Option<LineRange>,
}

struct Hunk {
    before: Option<SideInput>,
    after: Option<SideInput>,
    /// Both sides exist with **different** paths: a rename. The two paths name one
    /// file, so its before and after snapshots file under one canonical id.
    rename: bool,
}

/// The accumulated text and changed ranges for one (side, canonical file).
struct RawSide {
    path: String,
    text: Rc<str>,
    ranges: Vec<LineRange>,
}

/// One analyzed file snapshot: parsed once, with every declaration's qualified name
/// and the set the ranges touched (as indices into `decls`).
struct Analyzed {
    path: String,
    language: String,
    decls: Vec<Declaration>,
    /// Parallel to `decls`: `(kind, qualified name)`, the identity classification
    /// groups declarations by across the two sides.
    keys: Vec<(&'static str, String)>,
    /// Parallel to `decls`: each declaration's `[start_line, end_line)` span, so a
    /// hunk's range can be tested against it without re-parsing (review round-5 #2).
    line_spans: Vec<(usize, usize)>,
    /// Indices into `decls` the ranges touched (minimal, document order).
    touched: HashSet<usize>,
}

/// A file's two snapshots. `Absent` = the file did not exist on that side;
/// `Unsupported` = it existed but its language has no grammar; `Unparsed` = its parse
/// exceeded the deadline; `Analyzed` = parsed. `Unsupported` and `Unparsed` both mean
/// the side could not be read, so a declaration on the other side is `unknown`.
enum SideState {
    Absent,
    Unsupported,
    Unparsed,
    Analyzed(Analyzed),
}

/// Whether a side could not be read (no grammar, or the parse timed out), so the other
/// side's declarations cannot be classified `added`/`removed` against it.
fn is_unreadable(state: &SideState) -> bool {
    matches!(state, SideState::Unsupported | SideState::Unparsed)
}

pub fn changed_symbols(workspace: &Workspace, args: Option<JsonObject>) -> String {
    // One consistent snapshot: a concurrent load/unload cannot split the revision,
    // generation and loaded flag across two indexes (review #11).
    let (state, generation) = workspace.current_with_generation();
    let index_revision = state.as_ref().map(|s| s.gate.revision()).unwrap_or(0);
    let loaded = state.is_some();
    let take_max = state
        .as_ref()
        .map(|s| s.config.limits.take_max)
        .unwrap_or_else(|| workspace.take_max_override().unwrap_or(DEFAULT_TAKE_MAX));
    let meta = Meta::new(index_revision, generation);

    let result = (|| {
        let hunks = parse_hunks(&args)?;
        let skip = usize_arg(&args, "skip", 0)?;
        let take = page_take(usize_arg(&args, "take", 50)?, take_max);
        resolve(&hunks, skip, take, loaded)
    })();
    match result {
        Ok(data) => ok(data, &meta),
        Err(e) => fail(&e, &meta),
    }
}

/// The page size: the requested take, clamped into `[1, max(configured, 1)]`. The
/// `max(1)` keeps a workspace configured with `take-max = 0` from panicking `clamp`
/// (review #6).
fn page_take(requested: usize, configured_max: usize) -> usize {
    requested.clamp(1, configured_max.max(1))
}

/// The pure core: hunks (already parsed) and paging → the response `data`. Split
/// from the handler so it is testable without a live workspace — it reads no
/// server state, only the supplied text. `Err` is a caller-fixable refusal.
fn resolve(hunks: &[Hunk], skip: usize, take: usize, loaded: bool) -> Result<Value, String> {
    // Alias each rename's before path to its after path, so both snapshots of one
    // renamed file collapse to a single canonical id (review #5).
    let mut alias: BTreeMap<String, String> = BTreeMap::new();
    for h in hunks {
        if h.rename
            && let (Some(b), Some(a)) = (&h.before, &h.after)
        {
            alias.insert(b.path.clone(), a.path.clone());
        }
    }
    let canonical = |side: Side, path: &str| -> String {
        match side {
            Side::Before => alias.get(path).cloned().unwrap_or_else(|| path.to_string()),
            Side::After => path.to_string(),
        }
    };

    // Accumulate text and ranges per (canonical file, side); reject two hunks that
    // disagree on a side's text (review #9 — picking one would misresolve).
    let mut before_raw: BTreeMap<String, RawSide> = BTreeMap::new();
    let mut after_raw: BTreeMap<String, RawSide> = BTreeMap::new();
    for (i, h) in hunks.iter().enumerate() {
        for (side, input) in [(Side::Before, &h.before), (Side::After, &h.after)] {
            let Some(input) = input else { continue };
            let key = canonical(side, &input.path);
            let map = match side {
                Side::Before => &mut before_raw,
                Side::After => &mut after_raw,
            };
            match map.get_mut(&key) {
                Some(existing) => {
                    if existing.text != input.text {
                        return Err(format!(
                            "hunks[{i}] supplies text for {} that disagrees with an earlier hunk for the same file and side",
                            input.path
                        ));
                    }
                    if let Some(r) = input.range {
                        existing.ranges.push(r);
                    }
                }
                None => {
                    map.insert(
                        key,
                        RawSide {
                            path: input.path.clone(),
                            text: input.text.clone(),
                            ranges: input.range.into_iter().collect(),
                        },
                    );
                }
            }
        }
    }

    // Files whose two snapshots are byte-identical. A rename of such a file is a *pure*
    // rename — the path moved but the content did not — and only that case reports the
    // unchanged declarations. A rename that also edited (even only a top-level import,
    // which owns no declaration) is not pure, so it must not surface every declaration
    // (review round-7 #2).
    let identical: BTreeSet<String> = before_raw
        .iter()
        .filter(|(k, b)| after_raw.get(*k).is_some_and(|a| a.text == b.text))
        .map(|(k, _)| k.clone())
        .collect();

    // Parse each snapshot once and resolve its touched declarations.
    let mut unsupported: Vec<String> = Vec::new();
    let mut unparsed: Vec<String> = Vec::new();
    let files: BTreeMap<String, (SideState, SideState)> = {
        let mut keys: Vec<String> = before_raw.keys().chain(after_raw.keys()).cloned().collect();
        keys.sort();
        keys.dedup();
        keys.into_iter()
            .map(|k| {
                let before = analyze(before_raw.remove(&k), &mut unsupported, &mut unparsed);
                let after = analyze(after_raw.remove(&k), &mut unsupported, &mut unparsed);
                (k, (before, after))
            })
            .collect()
    };
    unsupported.sort();
    unsupported.dedup();
    unparsed.sort();
    unparsed.dedup();

    // A hunk is unresolved when it had changed lines but none landed in a
    // declaration on either side (imports, top-level statements) — review #6, once
    // per hunk, not once per side.
    let unresolved = hunks
        .iter()
        .filter(|h| {
            let had_range = h.before.as_ref().is_some_and(|s| s.range.is_some())
                || h.after.as_ref().is_some_and(|s| s.range.is_some());
            had_range && !hunk_resolves(h, &files, &canonical)
        })
        .count();

    // A canonical file is a rename target iff a before path aliases onto it; a pure
    // rename is one whose snapshots are also byte-identical.
    let rename_targets: BTreeSet<String> = alias.values().cloned().collect();
    let mut entries: Vec<Entry> = Vec::new();
    for (key, (before, after)) in &files {
        let pure_rename = rename_targets.contains(key) && identical.contains(key);
        classify_file(before, after, pure_rename, &mut entries);
    }
    entries.sort_by(|a, b| {
        a.sort_path
            .cmp(&b.sort_path)
            .then(a.sort_start.cmp(&b.sort_start))
    });

    let total = entries.len();
    let (mut added, mut removed, mut unknown) = (0u64, 0u64, 0u64);
    for e in &entries {
        match e.classification {
            "added" => added += 1,
            "removed" => removed += 1,
            _ => unknown += 1,
        }
    }

    let page: Vec<Value> = entries
        .iter()
        .skip(skip)
        .take(take)
        .map(Entry::to_json)
        .collect();
    let returned = page.len();

    Ok(json!({
        "symbols": page,
        "summary": { "total": total, "added": added, "removed": removed, "unknown": unknown },
        "paging": { "skip": skip, "take": take, "total": total, "returned": returned, "hasMore": skip + returned < total },
        // FR4: every result says what it could not resolve.
        "coverage": {
            "unsupportedLanguageFiles": unsupported,
            "unparsedFiles": unparsed,
            "hunksWithNoDeclaration": unresolved,
            "workspaceLoaded": loaded,
        },
    }))
}

/// Parse one raw side into a [`SideState`]. `None` in → `Absent`. A grammar-less path
/// → `Unsupported`; a parse that outruns the deadline → `Unparsed`. Both are disclosed
/// in coverage, respectively via `unsupported` and `unparsed`.
fn analyze(
    raw: Option<RawSide>,
    unsupported: &mut Vec<String>,
    unparsed: &mut Vec<String>,
) -> SideState {
    let Some(raw) = raw else {
        return SideState::Absent;
    };
    let Some((language, lang)) = detect_language(&raw.path) else {
        unsupported.push(raw.path);
        return SideState::Unsupported;
    };
    let deadline = Some(Instant::now() + PARSE_DEADLINE);
    let Some(decls) = declarations_of_within(&raw.text, lang, deadline) else {
        unparsed.push(raw.path);
        return SideState::Unparsed;
    };
    // One pass over the nesting tree for all qualified names, not one scan per
    // declaration (review round-8 #4).
    let keys: Vec<(&'static str, String)> = decls
        .iter()
        .zip(qualified_names(&decls))
        .map(|(d, q)| (d.kind, q))
        .collect();
    let line_spans = line_spans(&raw.text, &decls);
    let touched: HashSet<usize> = touched_indices(&raw.text, &decls, &raw.ranges)
        .into_iter()
        .collect();
    SideState::Analyzed(Analyzed {
        path: raw.path,
        language,
        decls,
        keys,
        line_spans,
        touched,
    })
}

/// Whether any of a hunk's ranged sides landed in a declaration.
fn hunk_resolves(
    hunk: &Hunk,
    files: &BTreeMap<String, (SideState, SideState)>,
    canonical: &impl Fn(Side, &str) -> String,
) -> bool {
    for (side, input) in [(Side::Before, &hunk.before), (Side::After, &hunk.after)] {
        let Some(input) = input else { continue };
        let Some(range) = input.range else { continue };
        let key = canonical(side, &input.path);
        let Some((before, after)) = files.get(&key) else {
            continue;
        };
        let state = match side {
            Side::Before => before,
            Side::After => after,
        };
        // Reuse the ownership `analyze` already computed: the hunk's range resolves
        // iff it overlaps a touched declaration's line span, so the tree is not
        // rebuilt per hunk (review round-5 #2).
        if let SideState::Analyzed(a) = state
            && a.touched.iter().any(|&i| {
                let (ds, de) = a.line_spans[i];
                ds < range.end && range.start < de
            })
        {
            return true;
        }
    }
    false
}

/// A declaration index paired with the snapshot it lives in — enough to read its
/// declaration, line span, and ancestor.
type Placed<'a> = (&'a Analyzed, usize);

/// A declaration's line span as **1-based inclusive** `[startLine, endLine]`, from the
/// structural layer's 0-based half-open `[start, end)`. This matches the shape a hunk
/// range is given in, so a result's span can be fed straight back as a range.
fn lines_1based((start, end): (usize, usize)) -> [usize; 2] {
    [start + 1, end]
}

/// Classify one file's two snapshots. Declarations group by `(kind, qualified name)`.
/// A **unique** group (the name occurs at most once per side — the common case) pairs
/// the sides directly: touched on either is an `unknown` edit carrying both spans;
/// present on only one is `added`/`removed` (or `unknown` when the other side is
/// unanalyzable, review #8). An **ambiguous** group (the same name occurs more than
/// once — overloads, or same-named methods scout cannot tell apart without a
/// signature) cannot be paired soundly, so every touched member is `unknown` with its
/// own span — the contract's honest structural answer. A pure rename surfaces each
/// unchanged declaration as `unknown` so the review sees both paths.
fn classify_file(before: &SideState, after: &SideState, pure_rename: bool, out: &mut Vec<Entry>) {
    let b = as_analyzed(before);
    let a = as_analyzed(after);
    let b_touched = |i: usize| b.is_some_and(|x| x.touched.contains(&i));
    let a_touched = |i: usize| a.is_some_and(|x| x.touched.contains(&i));

    let bg = b.map(group_by_key).unwrap_or_default();
    let ag = a.map(group_by_key).unwrap_or_default();
    let mut keys: BTreeSet<(&'static str, String)> = BTreeSet::new();
    keys.extend(bg.keys().cloned());
    keys.extend(ag.keys().cloned());

    for key in &keys {
        let bidx = bg.get(key).map(Vec::as_slice).unwrap_or(&[]);
        let aidx = ag.get(key).map(Vec::as_slice).unwrap_or(&[]);
        let bp = |i: usize| (b.expect("a before declaration implies a before side"), i);
        let ap = |i: usize| (a.expect("an after declaration implies an after side"), i);

        if bidx.len() > 1 || aidx.len() > 1 {
            if pure_rename {
                // Byte-identical content: the same declarations in the same order, so
                // position pairs them soundly even when the name repeats — one
                // `unknown` per declaration carrying both paths.
                for (&bi, &ai) in bidx.iter().zip(aidx) {
                    out.push(Entry::build("unknown", Some(bp(bi)), Some(ap(ai))));
                }
                continue;
            }
            // Ambiguous with differing content: no signature to pair overloads by, so
            // each touched member is `unknown` with its own span.
            for &i in bidx {
                if b_touched(i) {
                    out.push(Entry::build("unknown", Some(bp(i)), None));
                }
            }
            for &i in aidx {
                if a_touched(i) {
                    out.push(Entry::build("unknown", None, Some(ap(i))));
                }
            }
            continue;
        }

        // Unique group: the sides pair unambiguously.
        match (bidx.first().copied(), aidx.first().copied()) {
            (Some(bi), Some(ai)) => {
                if b_touched(bi) || a_touched(ai) || pure_rename {
                    out.push(Entry::build("unknown", Some(bp(bi)), Some(ap(ai))));
                }
            }
            (None, Some(ai)) if a_touched(ai) => {
                let class = if is_unreadable(before) {
                    "unknown"
                } else {
                    "added"
                };
                out.push(Entry::build(class, None, Some(ap(ai))));
            }
            (Some(bi), None) if b_touched(bi) => {
                let class = if is_unreadable(after) {
                    "unknown"
                } else {
                    "removed"
                };
                out.push(Entry::build(class, Some(bp(bi)), None));
            }
            _ => {}
        }
    }
}

/// Group a side's declaration indices by `(kind, qualified name)`, document order.
fn group_by_key(a: &Analyzed) -> BTreeMap<(&'static str, String), Vec<usize>> {
    let mut m: BTreeMap<(&'static str, String), Vec<usize>> = BTreeMap::new();
    for (i, key) in a.keys.iter().enumerate() {
        m.entry(key.clone()).or_default().push(i);
    }
    m
}

/// A classified changed declaration, ready to serialize.
struct Entry {
    classification: &'static str,
    kind: &'static str,
    name: Option<String>,
    before: Option<(String, [usize; 2])>,
    after: Option<(String, [usize; 2])>,
    ancestor: Option<(String, &'static str, Option<String>, [usize; 2])>,
    language: String,
    generated: bool,
    vendored: bool,
    sort_path: String,
    sort_start: usize,
}

impl Entry {
    /// Build an entry from the before and/or after resolution (each a declaration index
    /// and the snapshot it lives in). The **after** side is preferred for the reported
    /// name, kind, ancestor and flags — the current shape of the code; a pure removal
    /// falls back to before. Both spans are carried when both sides are given.
    fn build(classification: &'static str, before: Option<Placed>, after: Option<Placed>) -> Entry {
        let placed_span = |(a, i): Placed| (a.path.clone(), lines_1based(a.line_spans[i]));
        let (primary_a, primary_i) = after.or(before).expect("an entry has at least one side");
        let primary_d = &primary_a.decls[primary_i];
        let ancestor = addressable_ancestor_of(&primary_a.decls, primary_d).map(|ai| {
            let anc = &primary_a.decls[ai];
            (
                primary_a.path.clone(),
                anc.kind,
                anc.name.clone(),
                lines_1based(primary_a.line_spans[ai]),
            )
        });
        Entry {
            classification,
            kind: primary_d.kind,
            name: primary_d.name.clone(),
            before: before.map(placed_span),
            after: after.map(placed_span),
            ancestor,
            language: primary_a.language.clone(),
            generated: is_generated(&primary_a.path),
            vendored: is_vendored(&primary_a.path),
            sort_path: primary_a.path.clone(),
            sort_start: primary_d.byte_range.start,
        }
    }

    fn to_json(&self) -> Value {
        // `{startLine, endLine}` — the shared review-primitives range shape, so a
        // result span can be fed straight back as a hunk range and a call routes to
        // scout, glider, or tglider unchanged (review round-8 #5).
        let range = |[s, e]: [usize; 2]| json!({ "startLine": s, "endLine": e });
        let span = |s: &(String, [usize; 2])| json!({ "path": s.0, "range": range(s.1) });
        json!({
            "classification": self.classification,
            "kind": self.kind,
            "name": self.name,
            // Scout has no stable symbol key: it is structural, not compiler-backed.
            "stableKey": false,
            "before": self.before.as_ref().map(span),
            "after": self.after.as_ref().map(span),
            "addressableAncestor": self.ancestor.as_ref().map(|a| json!({
                "path": a.0, "kind": a.1, "name": a.2, "range": range(a.3), "stableKey": false,
            })),
            "language": self.language,
            "generated": self.generated,
            "vendored": self.vendored,
        })
    }
}

fn as_analyzed(state: &SideState) -> Option<&Analyzed> {
    match state {
        SideState::Analyzed(a) => Some(a),
        _ => None,
    }
}

/// `path → (language token, grammar)`, or `None` when no grammar covers it.
fn detect_language(path: &str) -> Option<(String, scout_structural::SupportLang)> {
    let token = scout_lexical::language::language_of(path)?;
    let lang = scout_structural::grammar_for(token)?;
    Some((token.to_string(), lang))
}

// ---- input parsing ----

fn parse_hunks(args: &Option<JsonObject>) -> Result<Vec<Hunk>, String> {
    let Some(Value::Array(items)) = args.as_ref().and_then(|a| a.get("hunks")) else {
        return Err("'hunks' is required and must be an array".to_string());
    };
    if items.is_empty() {
        return Err("'hunks' must not be empty".to_string());
    }
    // Identical snapshot texts (the same file across its hunks) share one allocation.
    let mut intern: HashSet<Rc<str>> = HashSet::new();
    let mut out = Vec::with_capacity(items.len());
    for (i, item) in items.iter().enumerate() {
        let obj = item
            .as_object()
            .ok_or_else(|| format!("hunks[{i}] must be an object"))?;
        let before = parse_side(obj, i, "before", &mut intern)?;
        let after = parse_side(obj, i, "after", &mut intern)?;
        if before.is_none() && after.is_none() {
            return Err(format!("hunks[{i}] has neither a before nor an after side"));
        }
        let rename = match (&before, &after) {
            (Some(b), Some(a)) => b.path != a.path,
            _ => false,
        };
        // A hunk that changed something must say where, checked per hunk so a sibling
        // hunk's range cannot excuse a missing one (review round-8 #2). A one-sided hunk
        // (pure addition or deletion) always needs a range. A two-sided hunk needs one
        // whenever its snapshots differ; a range-less two-sided hunk is only the
        // byte-identical context of a pure rename.
        let has_range = before.as_ref().is_some_and(|s| s.range.is_some())
            || after.as_ref().is_some_and(|s| s.range.is_some());
        let changed = match (&before, &after) {
            (Some(b), Some(a)) => b.text != a.text,
            _ => true,
        };
        if changed && !has_range {
            return Err(format!(
                "hunks[{i}] changes content but supplies no range; give the changed [startLine, endLine]"
            ));
        }
        out.push(Hunk {
            before,
            after,
            rename,
        });
    }
    Ok(out)
}

fn has_value(obj: &serde_json::Map<String, Value>, key: &str) -> bool {
    obj.get(key).is_some_and(|v| !v.is_null())
}

/// Return a shared handle to `s`, allocating it once and reusing it for every later
/// hunk that repeats the same file text. The set's own `Rc<str>` is the lookup key,
/// so each distinct text is stored once, not copied into a separate key (review
/// round-4 #3, round-5 refinement).
fn intern_text(intern: &mut HashSet<Rc<str>>, s: &str) -> Rc<str> {
    if let Some(shared) = intern.get(s) {
        return shared.clone();
    }
    let shared: Rc<str> = Rc::from(s);
    intern.insert(shared.clone());
    shared
}

/// Parse one side. Present iff its `<side>Path` is given; then `<side>Text` is
/// required and `<side>Range` optional. Text or a range **without** a path is
/// rejected, not silently dropped (review #13), so a two-sided edit cannot be
/// mistaken for a one-sided one.
fn parse_side(
    obj: &serde_json::Map<String, Value>,
    i: usize,
    side: &str,
    intern: &mut HashSet<Rc<str>>,
) -> Result<Option<SideInput>, String> {
    let path_key = format!("{side}Path");
    let path = match obj.get(&path_key) {
        None | Some(Value::Null) => {
            if has_value(obj, &format!("{side}Text")) || has_value(obj, &format!("{side}Range")) {
                return Err(format!(
                    "hunks[{i}] gives {side}Text/{side}Range without {path_key}"
                ));
            }
            return Ok(None);
        }
        // Normalize a native Windows path to scout's forward-slash convention, so the
        // vendored/generated checks, language detection, grouping, and the emitted
        // paths all match how scout reports everywhere else (review round-4 #5).
        Some(Value::String(s)) if !s.is_empty() => s.replace('\\', "/"),
        Some(_) => return Err(format!("hunks[{i}].{path_key} must be a non-empty string")),
    };
    let text_key = format!("{side}Text");
    let text = match obj.get(&text_key) {
        Some(Value::String(s)) => intern_text(intern, s),
        _ => {
            return Err(format!(
                "hunks[{i}].{text_key} is required (the full {side} file text) when {path_key} is given"
            ));
        }
    };
    let range_key = format!("{side}Range");
    let range = match obj.get(&range_key) {
        None | Some(Value::Null) => None,
        v => Some(parse_range(v, i, &range_key, &text)?),
    };
    Ok(Some(SideInput { path, text, range }))
}

/// A `{startLine, endLine}` object, 1-based inclusive — the shared review-primitives
/// range shape (review round-8 #5). Refused (not clamped) when malformed or past the
/// file: the tool rejects bad input; only the structural layer clamps.
fn parse_range(v: Option<&Value>, i: usize, key: &str, text: &str) -> Result<LineRange, String> {
    let obj = match v {
        Some(Value::Object(o)) => o,
        _ => {
            return Err(format!(
                "hunks[{i}].{key} must be an object {{ startLine, endLine }}"
            ));
        }
    };
    let n = |field: &str| obj.get(field).and_then(Value::as_u64).map(|u| u as usize);
    let (start, end) = match (n("startLine"), n("endLine")) {
        (Some(s), Some(e)) => (s, e),
        _ => {
            return Err(format!(
                "hunks[{i}].{key} needs positive integer startLine and endLine"
            ));
        }
    };
    if start < 1 || start > end {
        return Err(format!(
            "hunks[{i}].{key} must satisfy 1 <= start <= end; got [{start}, {end}]"
        ));
    }
    let lines = text.lines().count().max(1);
    if end > lines {
        let side = key.trim_end_matches("Range");
        return Err(format!(
            "hunks[{i}].{key} end line {end} is past the {lines}-line {side} text"
        ));
    }
    // 1-based inclusive [start, end] → 0-based half-open [start-1, end).
    Ok(LineRange {
        start: start - 1,
        end,
    })
}

/// A non-negative-integer paging argument, or the default when absent. A present but
/// non-integer value (`"100"`, `-1`, `1.5`) is an error, not silently defaulted —
/// the server does not auto-enforce the schema, so the tool rejects it like `find`
/// does (review #7).
fn usize_arg(args: &Option<JsonObject>, key: &str, default: usize) -> Result<usize, String> {
    match args.as_ref().and_then(|a| a.get(key)) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => v
            .as_u64()
            .map(|n| n as usize)
            .ok_or_else(|| format!("'{key}' must be a non-negative integer, got {v}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// json hunks → parsed → resolved data (the handler minus meta/workspace).
    fn run(hunks: Value) -> Result<Value, String> {
        let mut obj = serde_json::Map::new();
        obj.insert("hunks".to_string(), hunks);
        let parsed = parse_hunks(&Some(obj))?;
        resolve(&parsed, 0, 50, false)
    }

    fn classes(data: &Value) -> Vec<(String, String)> {
        data["symbols"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| {
                (
                    s["name"].as_str().unwrap_or("").to_string(),
                    s["classification"].as_str().unwrap().to_string(),
                )
            })
            .collect()
    }

    #[test]
    fn inserting_lines_into_a_function_is_a_change_not_an_addition() {
        // The modal review hunk: `@@ -1,1 +1,3 @@`. The before side is supplied with
        // its full text and no range (the file existed); the after range covers the
        // grown body. `f` exists on both sides → unknown, never added.
        let data = run(json!([{
            "beforePath": "src/lib.rs", "beforeText": "fn f() {\n    a();\n}\n",
            "afterPath": "src/lib.rs", "afterText": "fn f() {\n    a();\n    b();\n}\n",
            "afterRange": { "startLine": 3, "endLine": 3 },
        }]))
        .unwrap();
        assert_eq!(
            classes(&data),
            vec![("f".to_string(), "unknown".to_string())]
        );
    }

    #[test]
    fn a_genuinely_new_function_is_added() {
        // Same file on both sides; `g` is absent from the before text → added.
        let data = run(json!([{
            "beforePath": "src/lib.rs", "beforeText": "fn f() {}\n",
            "afterPath": "src/lib.rs", "afterText": "fn f() {}\nfn g() {}\n",
            "afterRange": { "startLine": 2, "endLine": 2 },
        }]))
        .unwrap();
        assert_eq!(classes(&data), vec![("g".to_string(), "added".to_string())]);
    }

    #[test]
    fn a_deleted_function_is_removed() {
        let data = run(json!([{
            "beforePath": "src/lib.rs", "beforeText": "fn f() {}\nfn g() {}\n", "beforeRange": { "startLine": 2, "endLine": 2 },
            "afterPath": "src/lib.rs", "afterText": "fn f() {}\n",
        }]))
        .unwrap();
        assert_eq!(
            classes(&data),
            vec![("g".to_string(), "removed".to_string())]
        );
    }

    #[test]
    fn same_named_methods_are_all_unknown_and_never_dropped() {
        // review round-5 #1: A.run and B.run share a bare qualified name (impl is not
        // a declaration), so the group is ambiguous — scout has no signature to pair
        // by. Each touched occurrence is reported `unknown`, none dropped, none
        // mis-classified (four here: two touched sides of two methods).
        let before =
            "impl A {\n    fn run(&self) { a(); }\n}\nimpl B {\n    fn run(&self) { b(); }\n}\n";
        let after =
            "impl A {\n    fn run(&self) { a2(); }\n}\nimpl B {\n    fn run(&self) { b2(); }\n}\n";
        let data = run(json!([{
            "beforePath": "src/lib.rs", "beforeText": before, "beforeRange": { "startLine": 2, "endLine": 2 },
            "afterPath": "src/lib.rs", "afterText": after, "afterRange": { "startLine": 2, "endLine": 2 },
        }, {
            "beforePath": "src/lib.rs", "beforeText": before, "beforeRange": { "startLine": 5, "endLine": 5 },
            "afterPath": "src/lib.rs", "afterText": after, "afterRange": { "startLine": 5, "endLine": 5 },
        }]))
        .unwrap();
        let cs = classes(&data);
        assert_eq!(cs.len(), 4, "every touched occurrence reported: {cs:?}");
        assert!(
            cs.iter().all(|(n, c)| n == "run" && c == "unknown"),
            "{cs:?}"
        );
    }

    #[test]
    fn a_deleted_overload_beside_an_edited_one_is_all_unknown_never_removed() {
        // review round-5 #1: the hard overload case — a deleted overload precedes an
        // edited same-name overload. Positional pairing would join the deleted one to
        // the edit and call the edit `removed`. The ambiguous-group rule reports every
        // touched occurrence `unknown`, so nothing is mis-classified.
        let before = "impl A {\n    fn run(&self, x: i32) { a(); }\n    fn run(&self, y: bool) { b(); }\n}\n";
        let after = "impl A {\n    fn run(&self, y: bool) { b2(); }\n}\n";
        let data = run(json!([{
            "beforePath": "src/lib.rs", "beforeText": before, "beforeRange": { "startLine": 2, "endLine": 2 },
            "afterPath": "src/lib.rs", "afterText": after,
        }, {
            "beforePath": "src/lib.rs", "beforeText": before, "beforeRange": { "startLine": 3, "endLine": 3 },
            "afterPath": "src/lib.rs", "afterText": after, "afterRange": { "startLine": 2, "endLine": 2 },
        }]))
        .unwrap();
        let cs = classes(&data);
        assert!(!cs.is_empty(), "{cs:?}");
        assert!(
            cs.iter().all(|(n, c)| n == "run" && c == "unknown"),
            "no false removed: {cs:?}"
        );
    }

    #[test]
    fn a_rename_with_an_unsupported_side_is_unknown_not_removed() {
        // review #8: the after path has no grammar, so the before-side declaration's
        // fate is unanalyzable; it must not read as removed.
        let data = run(json!([{
            "beforePath": "old.rs", "beforeText": "fn f() {}\n", "beforeRange": { "startLine": 1, "endLine": 1 },
            "afterPath": "new.bin", "afterText": "\u{0}\u{1}binary\n",
        }]))
        .unwrap();
        let cs = classes(&data);
        assert_eq!(cs.len(), 1);
        assert_eq!(
            cs[0].1, "unknown",
            "unsupported counterpart → unknown: {cs:?}"
        );
    }

    #[test]
    fn a_hunk_in_imports_is_counted_as_unresolved_once() {
        // review #6: a two-sided import edit touches no declaration; it counts once,
        // not once per side.
        let data = run(json!([{
            "beforePath": "src/lib.rs", "beforeText": "use std::io;\nfn f() {}\n", "beforeRange": { "startLine": 1, "endLine": 1 },
            "afterPath": "src/lib.rs", "afterText": "use std::fmt;\nfn f() {}\n", "afterRange": { "startLine": 1, "endLine": 1 },
        }]))
        .unwrap();
        assert_eq!(data["coverage"]["hunksWithNoDeclaration"], json!(1));
        assert_eq!(data["symbols"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn a_generated_path_is_flagged_generated_not_vendored() {
        // review #7: the two low-signal statuses are reported separately.
        let data = run(json!([{
            "afterPath": "src/api.g.cs", "afterText": "class C {\n    void M() {}\n}\n", "afterRange": { "startLine": 2, "endLine": 2 },
        }]))
        .unwrap();
        let s = &data["symbols"][0];
        assert_eq!(s["generated"], json!(true));
        assert_eq!(s["vendored"], json!(false));
    }

    #[test]
    fn a_vendored_path_is_flagged_vendored_not_generated() {
        let data = run(json!([{
            "afterPath": "vendor/lib/thing.rs", "afterText": "fn f() {}\nfn g() {}\n", "afterRange": { "startLine": 2, "endLine": 2 },
        }]))
        .unwrap();
        let s = &data["symbols"][0];
        assert_eq!(s["vendored"], json!(true));
        assert_eq!(s["generated"], json!(false));
    }

    #[test]
    fn orphaned_text_without_a_path_is_rejected() {
        // review #13: text with no path would silently drop the side and mis-read a
        // two-sided edit as one-sided.
        assert!(
            run(json!([{
                "beforeText": "fn f() {}\n", "beforeRange": { "startLine": 1, "endLine": 1 },
                "afterPath": "src/lib.rs", "afterText": "fn f() { x(); }\n", "afterRange": { "startLine": 1, "endLine": 1 },
            }]))
            .is_err()
        );
    }

    #[test]
    fn conflicting_text_for_one_file_side_is_rejected() {
        // review #9 note: two hunks disagreeing on a side's text would misresolve.
        assert!(
            run(json!([{
                "afterPath": "src/lib.rs", "afterText": "fn f() {}\n", "afterRange": { "startLine": 1, "endLine": 1 },
            }, {
                "afterPath": "src/lib.rs", "afterText": "fn g() {}\n", "afterRange": { "startLine": 1, "endLine": 1 },
            }]))
            .is_err()
        );
    }

    #[test]
    fn a_pure_rename_reports_each_declaration_with_both_paths() {
        // review #5 / FR1 verification: a rename with unchanged content and no ranges
        // resolves to one result per declaration, carrying both paths.
        let text = "fn f() {}\nfn g() {}\n";
        let data = run(json!([{
            "beforePath": "old.rs", "beforeText": text,
            "afterPath": "new.rs", "afterText": text,
        }]))
        .unwrap();
        let syms = data["symbols"].as_array().unwrap();
        assert_eq!(syms.len(), 2, "each declaration reported: {data}");
        for s in syms {
            assert_eq!(s["classification"], "unknown");
            assert_eq!(s["before"]["path"], "old.rs");
            assert_eq!(s["after"]["path"], "new.rs");
        }
    }

    #[test]
    fn a_pure_rename_pairs_overloads_with_both_paths() {
        // review round-6 #4: a byte-identical renamed file with same-name overloads
        // pairs each declaration (both paths), not one own-span entry per side —
        // identical content makes position a sound pairing.
        let text = "impl A {\n    fn run(&self, x: i32) {}\n    fn run(&self, y: bool) {}\n}\n";
        let data = run(json!([{
            "beforePath": "old.rs", "beforeText": text,
            "afterPath": "new.rs", "afterText": text,
        }]))
        .unwrap();
        let syms = data["symbols"].as_array().unwrap();
        assert_eq!(syms.len(), 2, "one paired result per declaration: {data}");
        for s in syms {
            assert_eq!(s["classification"], "unknown");
            assert_eq!(s["before"]["path"], "old.rs");
            assert_eq!(s["after"]["path"], "new.rs");
        }
    }

    #[test]
    fn a_rename_with_an_edit_reports_only_the_touched_declaration() {
        // review #5: a rename that also edits surfaces only the touched declaration,
        // still with both paths; the unchanged sibling is not a result.
        let before = "fn f() {}\nfn g() {}\n";
        let after = "fn f() { x(); }\nfn g() {}\n";
        let data = run(json!([{
            "beforePath": "old.rs", "beforeText": before, "beforeRange": { "startLine": 1, "endLine": 1 },
            "afterPath": "new.rs", "afterText": after, "afterRange": { "startLine": 1, "endLine": 1 },
        }]))
        .unwrap();
        let syms = data["symbols"].as_array().unwrap();
        assert_eq!(syms.len(), 1, "only f is a result: {data}");
        assert_eq!(syms[0]["name"], "f");
        assert_eq!(syms[0]["classification"], "unknown");
        assert_eq!(syms[0]["before"]["path"], "old.rs");
        assert_eq!(syms[0]["after"]["path"], "new.rs");
    }

    #[test]
    fn a_rename_that_only_edits_a_top_level_line_is_not_a_pure_rename() {
        // review round-7 #2: a renamed file whose only change is an import touches no
        // declaration. It must not read as a pure rename (which would surface every
        // declaration); the import hunk is unresolved and nothing moved.
        let data = run(json!([{
            "beforePath": "old.rs", "beforeText": "use std::io;\nfn f() {}\n", "beforeRange": { "startLine": 1, "endLine": 1 },
            "afterPath": "new.rs", "afterText": "use std::fmt;\nfn f() {}\n", "afterRange": { "startLine": 1, "endLine": 1 },
        }]))
        .unwrap();
        assert_eq!(
            data["symbols"].as_array().unwrap().len(),
            0,
            "no declaration moved: {data}"
        );
        assert_eq!(data["coverage"]["hunksWithNoDeclaration"], json!(1));
    }

    #[test]
    fn spans_are_reported_as_one_based_inclusive_lines() {
        // review round-7 #4: spans use scout's 1-based line convention and mirror the
        // input's [startLine, endLine] shape, not raw byte offsets.
        let data = run(json!([{
            "beforePath": "a.rs", "beforeText": "fn f() {\n    x();\n}\n",
            "afterPath": "a.rs", "afterText": "fn f() {\n    y();\n}\n", "afterRange": { "startLine": 2, "endLine": 2 },
        }]))
        .unwrap();
        let s = &data["symbols"][0];
        assert_eq!(
            s["after"]["range"],
            json!({ "startLine": 1, "endLine": 3 }),
            "f spans lines 1..=3 in the shared range shape: {data}"
        );
        assert!(
            s["after"]["lines"].is_null(),
            "no array-shaped span: {data}"
        );
    }

    #[test]
    fn an_edit_carries_both_the_before_and_after_span() {
        // review #2: an insertion supplies the before file as context (no range); the
        // resulting unknown edit must still carry the before span, not omit it.
        let data = run(json!([{
            "beforePath": "src/lib.rs", "beforeText": "fn f() {\n    a();\n}\n",
            "afterPath": "src/lib.rs", "afterText": "fn f() {\n    a();\n    b();\n}\n", "afterRange": { "startLine": 3, "endLine": 3 },
        }]))
        .unwrap();
        let s = &data["symbols"][0];
        assert_eq!(s["classification"], "unknown");
        assert!(
            !s["before"].is_null(),
            "the before span is populated: {data}"
        );
        assert!(!s["after"].is_null());
    }

    #[test]
    fn a_touched_inner_method_does_not_report_its_untouched_container() {
        // The minimal-touched invariant must survive the full-group refactor: a change
        // to a method reports the method, never its enclosing class.
        let before = "class C {\n    void m() { a(); }\n}\n";
        let after = "class C {\n    void m() { b(); }\n}\n";
        let data = run(json!([{
            "beforePath": "C.cs", "beforeText": before, "beforeRange": { "startLine": 2, "endLine": 2 },
            "afterPath": "C.cs", "afterText": after, "afterRange": { "startLine": 2, "endLine": 2 },
        }]))
        .unwrap();
        assert_eq!(
            classes(&data),
            vec![("m".to_string(), "unknown".to_string())],
            "{data}"
        );
    }

    #[test]
    fn page_take_never_panics_on_a_zero_configured_maximum() {
        // review #6: clamp(1, 0) would panic; the guard yields 1.
        assert_eq!(page_take(100_000, 0), 1);
        assert_eq!(page_take(100_000, 200), 200);
        assert_eq!(page_take(5, 200), 5);
    }

    #[test]
    fn a_non_integer_paging_argument_is_rejected() {
        // review #7: a string/negative take is an error, not a silent default.
        let mut s = serde_json::Map::new();
        s.insert("take".to_string(), json!("100"));
        assert!(usize_arg(&Some(s), "take", 50).is_err());
        let mut neg = serde_json::Map::new();
        neg.insert("skip".to_string(), json!(-1));
        assert!(usize_arg(&Some(neg), "skip", 0).is_err());
        assert_eq!(usize_arg(&None, "take", 50).unwrap(), 50);
    }

    #[test]
    fn a_windows_path_is_normalized_to_forward_slashes() {
        // review round-4 #5: a native path resolves (vendored recognized) and reports
        // with forward slashes.
        let data = run(json!([{
            "afterPath": "vendor\\lib\\thing.rs", "afterText": "fn f() {}\nfn g() {}\n", "afterRange": { "startLine": 2, "endLine": 2 },
        }]))
        .unwrap();
        let s = &data["symbols"][0];
        assert_eq!(
            s["vendored"],
            json!(true),
            "the vendored dir is recognized: {data}"
        );
        assert_eq!(s["after"]["path"], "vendor/lib/thing.rs", "{data}");
    }

    #[test]
    fn a_changed_diff_with_no_range_is_rejected_but_a_pure_rename_is_not() {
        // review round-4 #4: different text with no range is ambiguous and refused;
        // a byte-identical rename with no range stays valid.
        assert!(
            run(json!([{
                "beforePath": "a.rs", "beforeText": "fn f() {}\n",
                "afterPath": "a.rs", "afterText": "fn f() { x(); }\n",
            }]))
            .is_err()
        );
        assert!(
            run(json!([{
                "beforePath": "old.rs", "beforeText": "fn f() {}\n",
                "afterPath": "new.rs", "afterText": "fn f() {}\n",
            }]))
            .is_ok()
        );
    }

    #[test]
    fn a_range_less_changed_hunk_is_rejected_beside_a_ranged_sibling() {
        // review round-8 #2: validation is per hunk, so a sibling hunk's range cannot
        // excuse a two-sided hunk that changed content but gave no range.
        let before = "fn f() {}\nfn g() {}\n";
        let after = "fn f() { x(); }\nfn g() { y(); }\n";
        assert!(
            run(json!([
                { "beforePath": "a.rs", "beforeText": before, "beforeRange": { "startLine": 1, "endLine": 1 },
                  "afterPath": "a.rs", "afterText": after, "afterRange": { "startLine": 1, "endLine": 1 } },
                { "beforePath": "a.rs", "beforeText": before, "afterPath": "a.rs", "afterText": after }
            ]))
            .is_err()
        );
    }

    #[test]
    fn a_one_sided_hunk_without_a_range_is_rejected() {
        // review round-5 #3: a pure addition or deletion must give its range.
        assert!(run(json!([{ "afterPath": "a.rs", "afterText": "fn f() {}\n" }])).is_err());
        assert!(run(json!([{ "beforePath": "a.rs", "beforeText": "fn f() {}\n" }])).is_err());
    }
}
