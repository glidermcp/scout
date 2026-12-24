//! `find` routing: resolve `target`/`match`/`case` from explicit params and
//! query shape, and map missing tiers to the degradation table
//! (scout-architecture.md, "Tier degradation behavior"). Pure logic — no I/O —
//! so every rule is unit-testable.

use scout_lexical::StrictMode;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FindParams {
    pub query: String,
    pub target: String, // auto | files | content | symbols | structural | semantic
    pub match_mode: String, // auto | fuzzy | literal | regex | word
    pub case: String,   // auto | sensitive | insensitive
    pub path_prefix: Option<String>,
    pub globs: Vec<String>,
    pub languages: Vec<String>,
    pub skip: usize,
    pub take: usize,
    pub max_preview_chars: usize,
    pub path_style_absolute: bool,
    /// Resume an exhaustive scan or an immutable fuzzy result set.
    pub continuation_token: Option<String>,
}

/// What the tier backends should actually execute.
#[derive(Debug, PartialEq, Eq)]
pub enum Effective {
    FuzzyFiles,
    FuzzyContent,
    /// Native semantic (embedding) search — ranked, carries `score`, never
    /// exhaustive. Planned only when the tier is available (`resolve` is passed
    /// that fact); otherwise `semantic` degrades to `FuzzyContent`.
    Semantic,
    /// The `symbols` degradation: fuzzy identifiers over content + file names,
    /// merged and ranked, no fabricated `symbol` objects. The tool falls back
    /// to this when no shipped grammar covers the scope.
    FuzzyIdentifiers,
    /// Symbol-outline request for the tree-sitter backend. Like `Structural`,
    /// whether a grammar covers the scoped files is a runtime fact the pure
    /// router cannot see — so the tool decides: it answers natively where a
    /// grammar is present, else rewrites to `FuzzyIdentifiers` on the same
    /// query and sets `meta.degraded`.
    SymbolOutline,
    StrictPaths(StrictMode),
    StrictContent(StrictMode),
    /// Structural pattern for the ast-grep backend. Whether it can answer
    /// depends on the *scoped files'* languages — a runtime fact — so the
    /// degradation decision lives in the tool, not here; both fallbacks are
    /// pre-computed so the tool never re-derives them.
    Structural {
        /// The longest metavariable-free fragment, for the literal fallback
        /// when no shipped grammar can answer. `None` ⇒ valid empty result,
        /// never an error (invariant 7).
        fallback_fragment: Option<String>,
        /// A literal identifier every match must contain, letting the backend
        /// skip parsing files that cannot match.
        prefilter_token: Option<String>,
    },
    /// Structural pattern with no usable literal fragment: valid empty
    /// result, never an error (invariant 7).
    EmptyResult,
}

#[derive(Debug)]
pub struct Plan {
    /// Echoed in `data.route` (invariant 9): the *resolved* target and match.
    pub route_target: &'static str,
    pub route_match: &'static str,
    /// The tier that will answer. Everything the router can settle is lexical;
    /// a structural plan only *may* be answered structurally (it depends on the
    /// scoped languages), so the tool upgrades this when the backend answers.
    pub route_tier: &'static str,
    pub effective: Effective,
    /// The pattern to search (markers stripped; structural fragment extracted).
    pub pattern: String,
    pub case_insensitive: bool,
    /// The match mode the caller asked for, when they asked for one: an explicit
    /// `match`, or a `/re/`/`"quoted"` marker. `None` is `auto`, where the router
    /// chooses and no request can be lost. The tool compares this against the
    /// mode that really answered and discloses a difference, so no arm can drop
    /// a stated request in silence.
    pub requested_match: Option<&'static str>,
    pub degraded: Option<String>,
    /// An explicit `target: semantic` that fell back to lexical. The router has
    /// only a yes/no availability bit, so the tool replaces `degraded` with the
    /// slot's specific reason (downloading / loading / warming / failed).
    pub degraded_semantic: bool,
    /// An `auto` natural-language query that *would* have routed to semantic, but the
    /// tier was unavailable so it stayed on `content`. Distinct from
    /// `degraded_semantic`: `auto` reports `degraded: null` (its behavior is
    /// unchanged when semantic is off — issue contract), yet this still counts as
    /// semantic intent, so an idle-evicted tier re-warms on the default NL path
    /// instead of degrading it permanently.
    pub wanted_semantic: bool,
    pub hints: Vec<String>,
}

fn is_identifier(q: &str) -> bool {
    !q.is_empty()
        && q.chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && q.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn is_path_like(q: &str) -> bool {
    if q.chars().any(char::is_whitespace) {
        return false;
    }
    if q.contains('/') || q.contains('\\') {
        return true;
    }
    // A short trailing extension: "main.rs", "package.json".
    match q.rsplit_once('.') {
        Some((stem, ext)) => {
            !stem.is_empty()
                && (1..=8).contains(&ext.len())
                && ext.chars().all(|c| c.is_ascii_alphanumeric())
        }
        None => false,
    }
}

fn has_metavariables(q: &str) -> bool {
    if q.contains("$$$") {
        return true;
    }
    let bytes = q.as_bytes();
    q.char_indices().any(|(i, c)| {
        c == '$'
            && bytes
                .get(i + 1)
                .is_some_and(|b| b.is_ascii_uppercase() || *b == b'_')
    })
}

/// The longest metavariable-free *identifier* in a structural pattern (min 3
/// chars), used to skip parsing files that cannot match.
///
/// Deliberately not `structural_fragment`: that returns the longest contiguous
/// run including punctuation (e.g. `") -> Result"`), which a substring test
/// would miss under different formatting (`)  ->  Result`) and so could drop
/// real matches. A bare identifier is a *sound* necessary condition — under
/// ast-grep's default strictness a literal identifier token in the pattern
/// appears verbatim in every match, whatever the surrounding whitespace.
/// Case-sensitive: structural matching is.
fn structural_prefilter_token(q: &str) -> Option<String> {
    let masked = mask_metavariables(q);
    masked
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|token| {
            token.chars().count() >= 3
                && token
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        })
        .max_by_key(|token| token.chars().count())
        .map(str::to_string)
}

/// Replace every metavariable with a separator so neither the fragment nor the
/// identifier scan can span one — or mistake part of one for source text.
///
/// The forms are ast-grep's, transcribed from `ast-grep-core`'s
/// `extract_meta_var`: `$$$` and `$$$NAME` (multi), `$$NAME` (matches unnamed
/// nodes too), `$NAME`, and the `$_`-prefixed non-capturing spellings. Names are
/// `[A-Z_][A-Z0-9_]*`, so a lowercase `$name` or a `${…}` interpolation is
/// literal text to ast-grep and stays literal here. Missing a form is not
/// cosmetic: reading `$$$ARGS` as the word `ARGS` would let the prefilter skip
/// every file without it, dropping true matches.
fn mask_metavariables(q: &str) -> String {
    // The two arms are mutually exclusive by their `$` count, so this does not
    // rely on alternation order.
    let re = regex::Regex::new(r"\$\$\$[A-Z0-9_]*|\$\$?[A-Z_][A-Z0-9_]*").expect("static regex");
    re.replace_all(q, "\u{0}").into_owned()
}

/// The longest metavariable-free fragment of a structural pattern (min 3
/// chars), for the literal fallback when no shipped grammar covers the scope.
fn structural_fragment(q: &str) -> Option<String> {
    mask_metavariables(q)
        .split('\u{0}')
        .map(str::trim)
        .filter(|f| f.chars().count() >= 3)
        .max_by_key(|f| f.chars().count())
        .map(str::to_string)
}

/// Strip a forced-match marker: `/re/` → regex, `"quoted"` → literal.
fn strip_marker(q: &str) -> (String, Option<&'static str>) {
    let t = q.trim();
    if t.len() >= 3 && t.starts_with('/') && t.ends_with('/') {
        return (t[1..t.len() - 1].to_string(), Some("regex"));
    }
    if t.len() >= 3 && t.starts_with('"') && t.ends_with('"') {
        return (t[1..t.len() - 1].to_string(), Some("literal"));
    }
    (t.to_string(), None)
}

fn smart_case_insensitive(pattern: &str) -> bool {
    !pattern.chars().any(char::is_uppercase)
}

fn strict_mode(m: &str) -> StrictMode {
    match m {
        "regex" => StrictMode::Regex,
        "word" => StrictMode::Word,
        _ => StrictMode::Literal,
    }
}

pub fn resolve(params: &FindParams, semantic_available: bool) -> Plan {
    let (pattern, forced_match) = strip_marker(&params.query);

    // What the caller asked for, before any routing decides anything. A marker
    // beats an explicit `match`, which is the precedence step 2 always had.
    let requested_match: Option<&'static str> = match forced_match {
        Some(m) => Some(m),
        None => match params.match_mode.as_str() {
            "fuzzy" => Some("fuzzy"),
            "literal" => Some("literal"),
            "regex" => Some("regex"),
            "word" => Some("word"),
            _ => None,
        },
    };
    let strict_request = matches!(requested_match, Some("literal" | "regex" | "word"));
    // Set when an `auto` NL query would have routed to semantic but the tier is
    // down — see the `wanted_semantic` field.
    let mut wanted_semantic = false;

    // 1. Resolve the target.
    // Did a strict request pin `auto` to content? A path-shaped query loses the
    // `files` route that way, so the hint below names it (step 4).
    let mut pinned_by_strict_request = false;
    let target: &'static str = match params.target.as_str() {
        "files" => "files",
        "content" => "content",
        "symbols" => "symbols",
        "structural" => "structural",
        "semantic" => "semantic",
        _ => {
            // auto, in the spec's order (scout-architecture.md). A natural-
            // language query routes to semantic only when that tier is
            // available; otherwise it stays `content` (degraded: null), so
            // `auto` behavior is unchanged when semantic is off.
            //
            // A strict request comes first, before any shape rule.
            // literal, regex, and word name an exhaustive search over text, and
            // three of the five targets below answer something else entirely —
            // the symbol outline, a structural pattern, or a ranked semantic
            // page. Query shape must not overrule a mode the caller stated, so
            // shape decides only where the caller stated no preference.
            if strict_request {
                pinned_by_strict_request = true;
                "content"
            } else if has_metavariables(&pattern) {
                "structural"
            } else if is_path_like(&pattern) {
                "files"
            } else if is_identifier(&pattern) {
                "symbols"
            } else if semantic_available {
                "semantic"
            } else {
                // NL-shaped, but the tier is down: stays `content`, so `auto`'s
                // behavior is unchanged (degraded stays null). It still wanted
                // semantic, though — enough to re-warm an idle tier.
                wanted_semantic = true;
                "content"
            }
        }
    };

    // 2. Resolve the match mode.
    let match_mode: &'static str = match requested_match {
        Some(m) => m,
        None => match target {
            "files" | "symbols" | "semantic" => "fuzzy",
            _ => "literal",
        },
    };

    // 3. Resolve case.
    let case_insensitive = match params.case.as_str() {
        "sensitive" => false,
        "insensitive" => true,
        _ => smart_case_insensitive(&pattern),
    };

    // 4. Map to the backend execution + the degradations the router can settle
    //    on its own (structural's depends on runtime facts — see `Structural`).
    let mut degraded = None;
    let mut degraded_semantic = false;
    let mut hints = Vec::new();
    // The strict pin above sends a path-shaped query to the file text, where
    // `auto` alone would have searched the file names. Name the route it lost.
    // A regex gets no such hint: `is_path_like` reads a backslash as a path
    // separator, so `\bword\b` looks path-shaped and the advice would be wrong.
    if pinned_by_strict_request
        && matches!(match_mode, "literal" | "word")
        && is_path_like(&pattern)
    {
        hints.push(
            "a strict match searches the file text. This query looks like a path; \
             retry with {target: \"files\"} for the file names"
                .into(),
        );
    }
    let (effective, route_match, pattern) = match target {
        "files" => match match_mode {
            "fuzzy" => (Effective::FuzzyFiles, "fuzzy", pattern),
            m => (
                Effective::StrictPaths(strict_mode(m)),
                match_mode_static(m),
                pattern,
            ),
        },
        "content" => match match_mode {
            "fuzzy" => (Effective::FuzzyContent, "fuzzy", pattern),
            m => (
                Effective::StrictContent(strict_mode(m)),
                match_mode_static(m),
                pattern,
            ),
        },
        "symbols" => {
            // Whether a grammar covers the scoped files is a runtime fact the
            // router cannot see, so — like `structural` — set no `degraded`/
            // hints here; the tool answers natively via the tree-sitter outline
            // or degrades to fuzzy identifiers and says so.
            (Effective::SymbolOutline, "symbols", pattern)
        }
        "structural" => {
            // Whether the structural backend can answer depends on the scoped
            // files' languages, which the router cannot see — so no `degraded`
            // is set here; the tool decides and says so.
            let effective = Effective::Structural {
                fallback_fragment: structural_fragment(&pattern),
                prefilter_token: structural_prefilter_token(&pattern),
            };
            (effective, "structural", pattern)
        }
        "semantic" => {
            if semantic_available {
                // Native embedding search; the tool upgrades route.tier to
                // "semantic" when it answers (like structural/symbols).
                (Effective::Semantic, "semantic", pattern)
            } else {
                degraded = Some("semantic tier unavailable: no model; answered lexically".into());
                degraded_semantic = true;
                hints.push("try splitting the question into keyword content queries".into());
                (Effective::FuzzyContent, "fuzzy", pattern)
            }
        }
        _ => unreachable!("target resolved above"),
    };

    Plan {
        route_target: target,
        route_match,
        // Everything the router can settle answers lexically; a structural plan
        // is upgraded to "structural" by the tool iff the backend answers.
        route_tier: "lexical",
        effective,
        pattern,
        case_insensitive,
        requested_match,
        degraded,
        degraded_semantic,
        wanted_semantic,
        hints,
    }
}

fn match_mode_static(m: &str) -> &'static str {
    match m {
        "regex" => "regex",
        "word" => "word",
        "fuzzy" => "fuzzy",
        _ => "literal",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(query: &str) -> FindParams {
        FindParams {
            query: query.to_string(),
            target: "auto".into(),
            match_mode: "auto".into(),
            case: "auto".into(),
            path_prefix: None,
            globs: vec![],
            languages: vec![],
            skip: 0,
            take: 50,
            max_preview_chars: 200,
            path_style_absolute: false,
            continuation_token: None,
        }
    }

    /// Shadows `super::resolve` with the semantic tier OFF, so the routing tests
    /// that don't care read unchanged; the semantic-available cases call
    /// `super::resolve(_, true)` explicitly.
    fn resolve(p: &FindParams) -> Plan {
        super::resolve(p, false)
    }

    #[test]
    fn auto_identifier_routes_symbols() {
        let plan = resolve(&params("handle_request"));
        assert_eq!(plan.route_target, "symbols");
        assert_eq!(plan.route_match, "symbols");
        assert_eq!(
            plan.effective,
            Effective::SymbolOutline,
            "the tier decision (native outline vs fuzzy fallback) is the tool's — \
             whether a grammar covers the scope is a runtime fact; the router just plans it"
        );
        assert!(
            plan.degraded.is_none(),
            "no degrade decided in the pure router"
        );
        assert!(plan.hints.is_empty());
    }

    #[test]
    fn auto_pathlike_routes_files_fuzzy() {
        for q in ["src/api", "main.rs", r"src\api\handler.rs"] {
            let plan = resolve(&params(q));
            assert_eq!(plan.route_target, "files", "{q}");
            assert_eq!(plan.route_match, "fuzzy");
            assert_eq!(plan.effective, Effective::FuzzyFiles);
            assert!(plan.degraded.is_none());
        }
    }

    #[test]
    fn auto_nl_routes_content_literal_not_semantic() {
        let plan = resolve(&params("watcher debounce window"));
        assert_eq!(plan.route_target, "content");
        assert_eq!(plan.route_match, "literal");
        assert!(
            plan.degraded.is_none(),
            "auto skips the unavailable semantic step: degraded stays null"
        );
        // But it *wanted* semantic — the signal that re-warms an idle tier
        // without changing auto's degraded-null contract or setting degraded_semantic.
        assert!(
            plan.wanted_semantic,
            "an auto NL query wanted the semantic tier"
        );
        assert!(
            !plan.degraded_semantic,
            "yet auto never reports degraded_semantic"
        );
    }

    #[test]
    fn auto_nl_routes_semantic_when_available() {
        // Same NL query, semantic tier up → the auto step picks semantic.
        let plan = super::resolve(&params("watcher debounce window"), true);
        assert_eq!(plan.route_target, "semantic");
        assert_eq!(plan.route_match, "semantic");
        assert_eq!(plan.effective, Effective::Semantic);
        assert!(plan.degraded.is_none(), "a native answer is not degraded");
        assert!(
            !plan.wanted_semantic,
            "it got semantic, so nothing was wanted-but-missed"
        );
    }

    /// Issue #311: query shape used to overrule the mode the caller stated, and
    /// three of the five targets then dropped it without a word. So
    /// `{query: "ApplyDocumentAdded", match: "regex"}` answered from the symbol
    /// outline (a bare zero that reads as "not in the repository") and
    /// `{query: "A|B", match: "regex"}` from the semantic tier (a large `total`
    /// for a pattern that occurs nowhere).
    ///
    /// Every case runs with the semantic tier **up**: with it off the
    /// operator-shaped query falls through to `content` on its own, and the
    /// assertion would pass on the unfixed router.
    #[test]
    fn an_explicit_strict_match_pins_content_when_target_is_omitted() {
        for mode in ["literal", "regex", "word"] {
            for query in ["ApplyDocumentAdded", "CanApplyChange|ApplyChangesKind"] {
                let mut p = params(query);
                p.match_mode = mode.into();
                let plan = super::resolve(&p, true);
                assert_eq!(plan.route_target, "content", "{mode} {query}");
                assert_eq!(plan.route_match, mode, "{mode} {query}");
                assert_eq!(
                    plan.effective,
                    Effective::StrictContent(strict_mode(mode)),
                    "{mode} {query}"
                );
                assert_eq!(plan.requested_match, Some(mode), "{mode} {query}");
                assert!(plan.degraded.is_none(), "{mode} {query}");
            }
        }
    }

    /// The `/re/` and `"quoted"` markers state the same intent as an explicit
    /// `match`, so they pin the route the same way.
    #[test]
    fn a_forced_marker_pins_content_the_same_way() {
        // Both queries route to `files` without the pin: `is_path_like` reads a
        // backslash as a path separator, so `\bneedle\b` looks path-shaped, and
        // `main.rs` really is. Neither caller asked about file names.
        for (query, mode) in [(r"/\bneedle\b/", "regex"), ("\"main.rs\"", "literal")] {
            let plan = super::resolve(&params(query), true);
            assert_eq!(plan.route_target, "content", "{query}");
            assert_eq!(plan.route_match, mode, "{query}");
            assert_eq!(plan.requested_match, Some(mode), "{query}");
        }
    }

    /// The telemetry `match` field carries what the caller asked for, and a marker IS a
    /// request: `/re/` with `match` left at `auto` is a regex request. Reporting the raw
    /// argument would count every marked call as `auto` and invent a requested/resolved gap,
    /// which is the one thing the find_route event exists to measure.
    #[test]
    fn a_marker_is_the_requested_match_even_when_the_argument_is_auto() {
        for (query, requested) in [(r"/needle/", "regex"), ("\"main.rs\"", "literal")] {
            let p = params(query);
            assert_eq!(p.match_mode, "auto", "the argument really is auto: {query}");
            let plan = super::resolve(&p, true);
            assert_eq!(plan.requested_match.unwrap_or("auto"), requested, "{query}");
        }

        // And a caller who marked nothing and named nothing really did ask for auto.
        let plan = super::resolve(&params("ApplyDocumentAdded"), true);
        assert_eq!(plan.requested_match.unwrap_or("auto"), "auto");
    }

    /// The pin settles `auto` only. An explicit target is a deliberate caller
    /// choice and keeps its route — but the mode it drops is not lost: the tool
    /// reads `requested_match` and reports the substitution.
    #[test]
    fn an_explicit_target_still_wins_over_the_match_mode() {
        let mut p = params("ApplyDocumentAdded");
        p.target = "symbols".into();
        p.match_mode = "regex".into();
        let plan = super::resolve(&p, true);
        assert_eq!(plan.route_target, "symbols");
        assert_eq!(plan.route_match, "symbols");
        assert_eq!(plan.effective, Effective::SymbolOutline);
        assert_eq!(plan.requested_match, Some("regex"));

        let mut p = params("fn $NAME($$$)");
        p.target = "structural".into();
        p.match_mode = "literal".into();
        let plan = super::resolve(&p, true);
        assert_eq!(plan.route_target, "structural");
        assert_eq!(plan.route_match, "structural");
        assert_eq!(plan.requested_match, Some("literal"));
    }

    /// Only a strict mode names an exhaustive search over text. `fuzzy` asks for
    /// a ranking, which the symbol and semantic routes also give, so query shape
    /// still decides — and the tool discloses the substitution.
    #[test]
    fn a_fuzzy_request_does_not_pin_the_route() {
        let mut p = params("handle_request");
        p.match_mode = "fuzzy".into();
        let plan = super::resolve(&p, true);
        assert_eq!(plan.route_target, "symbols");
        assert_eq!(plan.route_match, "symbols");
        assert_eq!(plan.requested_match, Some("fuzzy"));
    }

    /// The pin takes the `files` route away from a path-shaped query, so the
    /// answer names it.
    #[test]
    fn a_pinned_path_shaped_query_names_the_files_route() {
        let mut p = params("main.rs");
        p.match_mode = "literal".into();
        let plan = super::resolve(&p, true);
        assert_eq!(plan.route_target, "content");
        assert!(
            plan.hints.iter().any(|h| h.contains(r#"target: "files""#)),
            "the route the pin took away is named: {:?}",
            plan.hints
        );

        // A regex gets no such hint. `\bmain\b` only looks path-shaped because
        // `is_path_like` reads the backslash as a path separator, and a search
        // over the file names is not what this caller wants.
        let mut p = params(r"\bmain\b");
        p.match_mode = "regex".into();
        let plan = super::resolve(&p, true);
        assert_eq!(plan.route_target, "content");
        assert!(plan.hints.is_empty(), "{:?}", plan.hints);
    }

    #[test]
    fn explicit_semantic_answers_natively_when_available() {
        let mut p = params("where do we handle inbound requests");
        p.target = "semantic".into();
        let plan = super::resolve(&p, true);
        assert_eq!(plan.route_target, "semantic");
        assert_eq!(plan.route_match, "semantic");
        assert_eq!(plan.effective, Effective::Semantic);
        assert!(plan.degraded.is_none());
        assert!(plan.hints.is_empty());
    }

    #[test]
    fn slash_wrapped_forces_regex_and_quoted_forces_literal() {
        let plan = resolve(&params(r"/fn \w+/"));
        assert_eq!(plan.route_match, "regex");
        assert_eq!(plan.pattern, r"fn \w+");
        assert_eq!(plan.effective, Effective::StrictContent(StrictMode::Regex));

        let plan = resolve(&params("\"exact phrase here\""));
        assert_eq!(plan.route_match, "literal");
        assert_eq!(plan.pattern, "exact phrase here");
    }

    #[test]
    fn explicit_structural_plans_the_backend_with_both_fallbacks() {
        let mut p = params("fn $NAME($$$) -> Result");
        p.target = "structural".into();
        let plan = resolve(&p);

        assert_eq!(plan.route_target, "structural");
        assert_eq!(plan.route_match, "structural");
        assert_eq!(
            plan.pattern, "fn $NAME($$$) -> Result",
            "the raw pattern reaches the backend; fragments are only fallbacks"
        );
        assert_eq!(
            plan.effective,
            Effective::Structural {
                fallback_fragment: Some(") -> Result".into()),
                prefilter_token: Some("Result".into()),
            },
            "fragment keeps punctuation for the literal fallback; the prefilter \
             is a bare identifier so formatting cannot hide a match"
        );
        assert!(
            plan.degraded.is_none(),
            "degradation depends on the scoped languages — the tool decides, not the router"
        );
        assert_eq!(
            plan.route_tier, "lexical",
            "the tool upgrades this if the backend answers"
        );
    }

    #[test]
    fn structural_without_literals_still_plans_the_backend() {
        let mut p = params("$A $B");
        p.target = "structural".into();
        let plan = resolve(&p);
        assert_eq!(
            plan.effective,
            Effective::Structural {
                fallback_fragment: None,
                prefilter_token: None,
            },
            "no fragment and no token: the backend parses unfiltered, and a \
             degrade would be a valid empty result (invariant 7)"
        );
    }

    #[test]
    fn prefilter_token_is_the_longest_identifier_outside_metavariables() {
        // `$NAME`/`$$$` must not contribute, and punctuation must not join
        // tokens: the winner here is the longest bare identifier.
        assert_eq!(
            structural_prefilter_token("fn $NAME($$$) -> HandleRequest"),
            Some("HandleRequest".into())
        );
        assert_eq!(
            structural_prefilter_token("impl $TRAIT for $TYPE { fn run(&self) {} }"),
            Some("self".into()),
            "longest identifier wins"
        );
        // Nothing ≥3 chars outside the metavariables.
        assert_eq!(structural_prefilter_token("$A.$B()"), None);
        assert_eq!(structural_prefilter_token("$$$"), None);
    }

    #[test]
    fn every_metavariable_form_is_masked_not_just_the_bare_ones() {
        // The prefilter is only sound if it never mistakes part of a
        // metavariable for source text. ast-grep also accepts the capturing
        // multi form `$$$ARGS` and the unnamed-node form `$$NAME`
        // (ast-grep-core meta_var.rs); reading `ARGS` as a literal would make
        // the backend skip every file lacking that word — dropping real
        // matches, the one failure mode a prefilter must never have.
        assert_eq!(
            structural_prefilter_token("fn $NAME($$$ARGS) { $$$ }"),
            None,
            "$$$ARGS is a metavariable, not a literal 'ARGS'"
        );
        assert_eq!(
            structural_prefilter_token("compute($$$ARGS)"),
            Some("compute".into()),
            "the real identifier still wins"
        );
        assert_eq!(
            structural_prefilter_token("$$NODE.method($$$REST)"),
            Some("method".into())
        );
        assert_eq!(structural_prefilter_token("$$$_IGNORED"), None);
        // A `$` that is not a metavariable stays literal, exactly as ast-grep
        // reads it: `${` is not a metavariable, and `$name` is lowercase.
        assert_eq!(
            structural_prefilter_token("`${interpolated}`"),
            Some("interpolated".into())
        );
        assert_eq!(
            structural_prefilter_token("$name + $OTHER"),
            Some("name".into())
        );
        // And the degraded fallback must not carry a metavariable's name either
        // (it does keep punctuation — it is the longest contiguous run).
        assert_eq!(
            structural_fragment("fn $NAME($$$ARGS) -> Result"),
            Some(") -> Result".into())
        );
    }

    #[test]
    fn explicit_semantic_degrades_to_fuzzy_content() {
        let mut p = params("where do we retry failed requests");
        p.target = "semantic".into();
        let plan = resolve(&p);
        assert_eq!(plan.effective, Effective::FuzzyContent);
        assert_eq!(
            plan.degraded.as_deref(),
            Some("semantic tier unavailable: no model; answered lexically")
        );
    }

    #[test]
    fn smart_case_and_forced_case() {
        assert!(
            resolve(&params("needle")).case_insensitive,
            "all-lowercase → insensitive"
        );
        assert!(
            !resolve(&params("Needle")).case_insensitive,
            "uppercase → sensitive"
        );
        let mut p = params("NEEDLE");
        p.case = "insensitive".into();
        assert!(
            resolve(&p).case_insensitive,
            "forced insensitive beats smart-case"
        );
    }

    // The symbols degradation's sibling/retry hint moved from the router to the
    // tool (it depends on the scoped languages, a runtime fact), so it is
    // covered at the e2e level now, not here.

    #[test]
    fn explicit_content_word() {
        let mut p = params("scout");
        p.target = "content".into();
        p.match_mode = "word".into();
        let plan = resolve(&p);
        assert_eq!(plan.effective, Effective::StrictContent(StrictMode::Word));
        assert_eq!(plan.route_match, "word");
    }

    #[test]
    fn metavariable_query_autoroutes_structural() {
        let plan = resolve(&params("fn $NAME($$$)"));
        assert_eq!(plan.route_target, "structural");
        assert!(
            matches!(plan.effective, Effective::Structural { .. }),
            "auto-routed structural reaches the backend, not a lexical degradation"
        );
    }
}
