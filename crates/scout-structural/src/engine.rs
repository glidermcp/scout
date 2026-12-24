//! The structural engine: ast-grep patterns matched against parsed sources.
//!
//! Parse-on-demand, no resident AST cache — deliberately. The membership index
//! is not a content index: a modify of an already-indexed file changes no
//! membership and does not bump `indexRevision` (see `scout_lexical`'s
//! `apply_changes`), so a cache keyed on revision would serve stale trees after
//! an edit. Reading from disk per query is the same contract the strict tier
//! keeps, and it is what makes results honest (invariant 6).
//!
//! Cost is bounded three ways: a literal-identifier prefilter skips parsing
//! files that cannot match, `parse_cap` bounds the fan-out when no prefilter
//! token exists, and the shared deadline/count-cap stop long scans — each
//! reporting `partial` rather than truncating silently.

use ast_grep_core::matcher::MatcherExt;
use ast_grep_core::tree_sitter::StrDoc;
use ast_grep_core::{Language, Matcher, Pattern};
use ast_grep_language::SupportLang;
// Shared with the lexical tier so both agree on which files are readable text.
use scout_core::scan::{
    ScanFingerprint, ScanRead, ScanStop, StopReason, build_preview, file_fingerprint,
    read_scannable,
};
use std::collections::HashMap;
use std::path::Path;
use std::time::Instant;

pub struct StructuralCaps {
    pub deadline: Option<Instant>,
    pub max_preview_chars: usize,
    /// Upper bound on files parsed in one query (the prefilter usually keeps
    /// this far lower); hitting it marks the scan `partial`.
    pub parse_cap: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructuralMatch {
    pub path: String,
    /// 1-based line/column; columns are character-based, matching the strict
    /// tier's contract (ast-grep reports zero-based byte positions).
    pub line: u64,
    pub column: u64,
    pub end_line: u64,
    pub end_column: u64,
    /// The matched construct's first line, ellipsized around the match.
    pub preview: String,
    /// Character-offset spans into `preview`.
    pub spans: Vec<(usize, usize)>,
    /// The matched node's grammar kind, e.g. `function_item`.
    pub node_kind: String,
}

pub struct StructuralOutcome {
    pub fingerprint: ScanFingerprint,
    pub window: Vec<StructuralMatch>,
    pub total: usize,
    /// A deadline, an unreadable/oversized file, or `parse_cap` cut the scan.
    pub partial: bool,
    /// How many in-scope files this scan got through — the scope size on a
    /// complete scan, otherwise where coverage ended (a cut scan covers a
    /// sorted prefix, so the server must disclose it).
    ///
    /// Counts files the scan reached a **conclusion** about, including ones the
    /// prefilter ruled out without parsing. A file the scan abandoned — the
    /// deadline expired before or during its parse, or `parse_cap` stopped it —
    /// is not counted, because `stop` already names it as where coverage ended
    /// and counting it too would have the INCOMPLETE SCAN hint claim coverage of
    /// the very file it points at.
    pub scanned_files: usize,
    /// Where and why the scan stopped early; `None` on a complete scan. The
    /// reason travels with the stop because each limit has a different remedy —
    /// the parse cap is not fixed by raising the time budget.
    pub stop: Option<ScanStop>,
}

/// Where a member declaration has to sit before its grammar will read it as
/// one, and which standalone readings mean the grammar did not.
///
/// ast-grep parses a pattern on its own, so the pattern has to be valid at the
/// grammar's root. A C# member is not: `public void $NAME() { $$$ }` at file
/// scope is a *top-level statement*, and the grammar reads it as a
/// `local_function_statement` — a clean parse of a different construct, which
/// then matches no `method_declaration` in any file. That is issue #420, and it
/// is why whole types and bare expressions matched while no member ever did.
///
/// `wrapper` is the smallest source that puts the pattern where members live.
/// `misread` names the standalone kinds that mean the grammar fell back to its
/// top-level-statement reading; a pattern that failed to compile standalone
/// counts too. `members` is what the wrapped reading must produce to be kept.
///
/// Both lists are needed, and the reason is `Log($A)`. Wrapped in a class it
/// parses as a `constructor_declaration`, which would match a constructor of a
/// class called `Log` — a wrong answer, not a missing one. Its standalone
/// reading is an `invocation_expression`, a complete expression rather than a
/// fallback, so `misread` rejects it and the wrapper is dropped.
struct MemberContext {
    wrapper: (&'static str, &'static str),
    misread: &'static [&'static str],
    members: &'static [&'static str],
    /// Words that can only open a declaration in this grammar.
    ///
    /// The second signal, for patterns the grammar cannot read standalone at
    /// all. `public static Money operator +($$$) { $$$ }` is one — an operator
    /// is not valid at the root — and so is `impl $T { $$$ }`, which as C# is a
    /// property called `$T` of type `impl`. A leading modifier separates them,
    /// and it is what the zero-hit hint already tells callers to write.
    modifiers: &'static [&'static str],
}

/// The grammars whose member declarations do not parse standalone.
///
/// Java is here for fields only: its grammar accepts a method declaration at the
/// root, so `public void $NAME() { $$$ }` already matched, while
/// `private int $F;` was read as a `local_variable_declaration` and did not.
/// The other seven linked grammars need no entry — a Rust `fn`, a Python `def`,
/// and a Go `func` are all valid at their root.
fn member_context(lang: SupportLang) -> Option<MemberContext> {
    match lang {
        SupportLang::CSharp => Some(MemberContext {
            wrapper: ("public class __ScoutCtx { ", " }"),
            misread: &[
                "local_function_statement",
                "local_declaration_statement",
                "global_statement",
            ],
            members: &[
                "method_declaration",
                "field_declaration",
                "property_declaration",
                "constructor_declaration",
                "destructor_declaration",
                "event_declaration",
                "event_field_declaration",
                "indexer_declaration",
                "operator_declaration",
                // A distinct kind, and `symbols.rs` already reports it as a
                // callable member; omitting it would leave `public static
                // implicit operator $T($$$) { $$$ }` matching nothing.
                "conversion_operator_declaration",
                "delegate_declaration",
            ],
            modifiers: &[
                "public",
                "private",
                "protected",
                "internal",
                "static",
                "readonly",
                "const",
                "virtual",
                "override",
                "abstract",
                "sealed",
                "async",
                "extern",
                "unsafe",
                "partial",
                "volatile",
                "required",
                "event",
                "delegate",
            ],
        }),
        SupportLang::Java => Some(MemberContext {
            wrapper: ("class __ScoutCtx { ", " }"),
            misread: &["local_variable_declaration", "expression_statement"],
            members: &["field_declaration", "constructor_declaration"],
            modifiers: &[
                "public",
                "private",
                "protected",
                "static",
                "final",
                "abstract",
                "synchronized",
                "native",
                "transient",
                "volatile",
                "strictfp",
            ],
        }),
        _ => None,
    }
}

/// The kind ast-grep matches on: descend while the node is an only child, the
/// same walk `Pattern::single_matcher` does.
fn effective_kind(pattern: &str, lang: SupportLang) -> Option<String> {
    let processed = lang.pre_process_pattern(pattern);
    let ast = crate::parse_within(&processed, lang, None)?;
    let mut node = ast.root();
    loop {
        let only = {
            let mut children = node.children();
            match (children.next(), children.next()) {
                (Some(only), None) => only,
                _ => break,
            }
        };
        node = only;
    }
    Some(node.kind().to_string())
}

/// The kind of the node that spans exactly the wrapped pattern — the selector
/// `Pattern::contextual` needs, discovered from the grammar rather than listed
/// per construct. Positions are taken after `pre_process_pattern`, because that
/// is the text the parser sees (`$NAME` reaches it as `µNAME`).
///
/// Returns the kind, whether the reading is *flawless* (no recovery at all), and
/// whether it recovered *beyond* what a metavariable always costs. The caller
/// needs both to decide how far to trust the wrapper.
fn wrapped_selector(
    pattern: &str,
    lang: SupportLang,
    ctx: &MemberContext,
) -> Option<(String, bool, bool)> {
    let (prefix, suffix) = ctx.wrapper;
    let start = lang.pre_process_pattern(prefix).len();
    let end = start + lang.pre_process_pattern(pattern).len();
    let raw = format!("{prefix}{pattern}{suffix}");
    let wrapped = lang.pre_process_pattern(&raw);
    let ast = crate::parse_within(&wrapped, lang, None)?;
    // Descend into whichever child still contains the span, so the first node
    // with exactly that span is the outermost one — the declaration itself,
    // never the identifier nested inside it.
    let mut node = ast.root();
    loop {
        let range = node.range();
        if range.start == start && range.end == end {
            let (any, beyond) = errors_within(&node);
            return Some((node.kind().to_string(), !any, beyond));
        }
        let next = node
            .children()
            .find(|c| c.range().start <= start && c.range().end >= end)?;
        node = next;
    }
}

/// Where the grammar had to recover inside this node, split by whether the
/// recovery is one a metavariable always causes.
///
/// A pattern the wrapper does not really fit still produces *a* node, so the
/// kind alone cannot say the reading is sound. The recovery nodes underneath it
/// can — but only once the placeholders are discounted: `$$$` reaches the parser
/// as `µµµ`, which is not valid anywhere, so *every* C# method pattern carries
/// one error node and a plain error check would reject the whole feature.
///
/// Returns `(any, beyond_metavariables)`. The `&` in `fn $NAME(&self) { $$$ }`
/// is the second kind, which is how a Rust method is kept out of C#.
fn errors_within(node: &ast_grep_core::Node<'_, StrDoc<SupportLang>>) -> (bool, bool) {
    let mut any = false;
    let mut beyond = false;
    for n in node.dfs() {
        let kind = n.kind();
        if kind != "ERROR" && kind != "MISSING" {
            continue;
        }
        any = true;
        // A placeholder and nothing else: `µµµ`, or `µNAME` where the grammar
        // could not take an identifier.
        let placeholder_only = n
            .text()
            .chars()
            .all(|c| c == 'µ' || c.is_alphanumeric() || c == '_');
        beyond |= !placeholder_only;
    }
    (any, beyond)
}

/// Compile `pattern` for `lang` into the variants that should match it, or
/// `None` when it is not usable structural syntax for that grammar.
///
/// The single home for the ERROR-node rejection, so `compiles` (which decides
/// the degrade) and `search` (which does the matching) cannot drift.
/// `try_new` returns `Ok` even for a pattern tree-sitter only parses as an
/// `ERROR` node (e.g. the incomplete expression `123+`): the failure is
/// reachable only via `has_error`. Rejecting it here is what makes the caller
/// degrade to the literal search rather than the native tier returning an
/// exhaustive-but-empty (or spurious) structural answer.
///
/// **The standalone reading is never replaced, only added to.** Wrapping is a
/// second reading of the same text, and for some patterns the standalone one is
/// the right answer: wrapped in a class, `public class $C { $$$ }` stops
/// matching a top-level type and `Log($A)` stops matching a call. Keeping both
/// means today's matches survive by construction and the new ones are additions
/// (see [`MemberContext`] for the guard that decides when a wrapper is kept).
fn compile_pattern(pattern: &str, lang: SupportLang) -> Option<Vec<Pattern>> {
    let standalone = Pattern::try_new(pattern, lang)
        .ok()
        .filter(|p| !p.has_error());

    let mut variants = Vec::new();
    if let Some(ctx) = member_context(lang) {
        // How far the wrapper is trusted depends on what the grammar made of
        // the pattern on its own.
        //
        // Read as a top-level statement, it is a member the grammar relocated,
        // so the wrapped reading is believed through the error a `$$$` always
        // leaves behind — but not through any other, which is what keeps the
        // Rust `fn $NAME(&self) { $$$ }` out of C#: its `&` is a recovery the
        // placeholders do not explain.
        //
        // Read as nothing at all, there is no relocation signal, so the wrapper
        // has to earn it another way: a flawless parse, or a leading modifier.
        // An operator and an indexer are only reachable through the second —
        // neither is valid at the root, and both carry a `$$$` that keeps the
        // parse from being flawless.
        //
        // Together they keep out `impl $T { $$$ }`, which as C# is a property
        // called `$T` of type `impl` — structurally valid and entirely wrong.
        // It opens with no modifier and its `$$$` costs it the flawless parse,
        // so it stays incompatible, and the caller keeps the
        // `does not compile for csharp` disclosure that sends them somewhere
        // that can answer.
        let standalone_kind = effective_kind(pattern, lang);
        let relocated = standalone_kind
            .as_deref()
            .is_some_and(|k| ctx.misread.contains(&k));
        let opens_with_modifier = pattern
            .split_whitespace()
            .next()
            .is_some_and(|w| ctx.modifiers.contains(&w));
        if (relocated || standalone.is_none())
            && let Some((selector, flawless, beyond_metavariables)) =
                wrapped_selector(pattern, lang, &ctx)
            && !beyond_metavariables
            && (relocated || flawless || opens_with_modifier)
            && ctx.members.contains(&selector.as_str())
        {
            let (prefix, suffix) = ctx.wrapper;
            let contextual =
                Pattern::contextual(&format!("{prefix}{pattern}{suffix}"), &selector, lang)
                    .ok()
                    .filter(|p| !p.has_error());
            variants.extend(contextual);
        }
    }
    // Standalone first, so a node both readings match reports the kind the
    // caller's own pattern names.
    variants.splice(0..0, standalone);

    (!variants.is_empty()).then_some(variants)
}

/// Whether `pattern` is valid structural syntax for `lang`. Callers check this
/// up front so a degrade is decided before any file is read — and so a pattern
/// that no present grammar can parse never masquerades as an empty structural
/// answer.
///
/// A pattern can still compile and match nothing — `public class $C { public
/// void Reset() { $$$ } }` asks for a class whose body is *exactly* that one
/// method — but it is no longer true that a C# member can never match. See
/// [`compile_pattern`].
pub fn compiles(pattern: &str, lang: SupportLang) -> bool {
    compile_pattern(pattern, lang).is_some()
}

/// How often the node walk checks the deadline.
///
/// The walk has no natural bound of its own — a match cap gave it one until
/// that was removed, and even then a request paging deep raised the cap by its
/// own `skip`. So the walk keeps a clock: one large file would otherwise
/// outlast `limits.find-budget-ms` by itself. The lexical tier bounds its
/// per-line loop for the same reason.
const DEADLINE_CHECK_EVERY_NODES: usize = 512;

/// Match `pattern` structurally across `files` (workspace-relative path paired
/// with the grammar that parses it — the caller resolves both, so tier crates
/// stay independent). `prefilter_token` is a literal identifier that must occur
/// in any match; when present, files lacking it are never parsed.
pub fn search(
    root: &Path,
    files: &[(String, SupportLang)],
    pattern: &str,
    prefilter_token: Option<&str>,
    skip: usize,
    take: usize,
    caps: &StructuralCaps,
) -> StructuralOutcome {
    let mut out = StructuralOutcome {
        fingerprint: ScanFingerprint::default(),
        window: Vec::new(),
        total: 0,
        partial: false,
        scanned_files: 0,
        stop: None,
    };
    // Compile once per grammar actually present in scope. A pattern that is not
    // valid syntax for a grammar is skipped, never an error (invariant 7).
    let mut compiled: HashMap<SupportLang, Option<Vec<Pattern>>> = HashMap::new();
    let mut parsed = 0usize;

    'files: for (rel, lang) in files {
        if let Some(deadline) = caps.deadline
            && Instant::now() >= deadline
        {
            out.partial = true;
            out.stop = Some(ScanStop::new(rel, StopReason::Budget));
            break;
        }
        out.scanned_files += 1;

        let pats = compiled
            .entry(*lang)
            .or_insert_with(|| compile_pattern(pattern, *lang));
        let Some(pats) = pats.as_ref() else {
            continue; // pattern invalid for this grammar (see `compiles`)
        };

        let abs = root.join(rel);
        let read = read_scannable(&abs);
        out.fingerprint.push(file_fingerprint(rel, &read));
        let bytes = match read {
            Ok(ScanRead::Text(bytes)) => bytes,
            Ok(ScanRead::Binary) => continue,
            // Oversized or unreadable while in scope: no completeness promise.
            Ok(ScanRead::TooLarge) | Err(_) => {
                out.partial = true;
                continue;
            }
        };
        let text = String::from_utf8_lossy(&bytes);

        // The prefilter is a *necessary condition*: under ast-grep's default
        // strictness a literal identifier in the pattern appears verbatim in
        // every match, so a file without it cannot match and need not parse.
        if let Some(token) = prefilter_token
            && !text.contains(token)
        {
            continue;
        }

        if parsed >= caps.parse_cap {
            out.partial = true;
            // Not counted in `scanned_files`: nothing was concluded about this
            // file, so the INCOMPLETE SCAN hint must not claim coverage of the
            // very file `stop` points at. Same convention as the deadline check
            // at the top of the loop, which breaks *before* the increment.
            out.scanned_files -= 1;
            out.stop = Some(ScanStop::new(rel, StopReason::ParseCap));
            break;
        }
        parsed += 1;

        let starts = line_starts_of(&text);
        // Bounded inside the parse as well as between files: error recovery is
        // superlinear, so one file whose content is not the language its
        // extension claims can outlast the whole budget on its own (issue #298,
        // and see `parse_within`).
        let Some(ast) = crate::parse_within(text.as_ref(), *lang, caps.deadline) else {
            out.partial = true;
            // See the parse-cap exit above: an abandoned parse concluded nothing
            // about this file, so it is not part of the covered prefix.
            out.scanned_files -= 1;
            out.stop = Some(ScanStop::new(rel, StopReason::Budget));
            break;
        };
        // `find_all` is this walk: a dfs, a kind prefilter, then the match test.
        // It is spelled out so the deadline can be read per *node*. Counting
        // yielded matches instead leaves the traversal *between* two matches
        // unbounded, and one large unmatched subtree is enough to outlast the
        // budget on its own.
        // One kind set per variant: a node is tested against a variant only
        // when that variant could match its kind.
        let kinds: Vec<_> = pats.iter().map(|p| p.potential_kinds()).collect();
        for (seen, node) in ast.root().dfs().enumerate() {
            if seen % DEADLINE_CHECK_EVERY_NODES == 0
                && let Some(deadline) = caps.deadline
                && Instant::now() >= deadline
            {
                out.partial = true;
                // Cut inside the walk: this file is not covered, same as the
                // abandoned parse above.
                out.scanned_files -= 1;
                out.stop = Some(ScanStop::new(rel, StopReason::Budget));
                break 'files;
            }
            // First variant that matches wins, so one node is one match however
            // many readings of the pattern reach it.
            let hit = pats.iter().zip(&kinds).find_map(|(pat, kind)| match kind {
                Some(k) if !k.contains(node.kind_id().into()) => None,
                _ => pat.match_node(node.clone()),
            });
            let Some(hit) = hit else {
                continue;
            };
            if out.total >= skip && out.window.len() < take {
                let range = hit.range();
                let (line, column) = line_col(&text, &starts, range.start);
                let (end_line, end_column) = line_col(&text, &starts, range.end);
                let (preview, spans) = preview_of(
                    &text,
                    &starts,
                    range.start,
                    range.end,
                    caps.max_preview_chars,
                );
                out.window.push(StructuralMatch {
                    path: rel.clone(),
                    line,
                    column,
                    end_line,
                    end_column,
                    preview,
                    spans,
                    node_kind: hit.kind().to_string(),
                });
            }
            out.total += 1;
        }

        // The parse and traversal above can themselves exhaust the budget on a
        // large file. The top-of-loop check guards the *next* file; without a
        // check here too, a deadline crossed inside the last (or only) file
        // would exit clean and mislabel the scan exhaustive. Mirrors the strict
        // tier's in-file DEADLINE_CHECK_EVERY_LINES guard (completeness contract).
        if let Some(deadline) = caps.deadline
            && Instant::now() >= deadline
        {
            out.partial = true;
            out.stop = Some(ScanStop::new(rel, StopReason::Budget));
            break;
        }
    }

    out
}

/// Byte offsets of each line start (index 0 is the first line).
pub(crate) fn line_starts_of(text: &str) -> Vec<usize> {
    let mut starts = vec![0usize];
    starts.extend(text.match_indices('\n').map(|(i, _)| i + 1));
    starts
}

/// Byte offset → (1-based line, 1-based character column).
pub(crate) fn line_col(text: &str, starts: &[usize], byte: usize) -> (u64, u64) {
    let idx = starts.partition_point(|&s| s <= byte).saturating_sub(1);
    let column = text[starts[idx]..byte.min(text.len())].chars().count() + 1;
    (idx as u64 + 1, column as u64)
}

/// The line containing `start`, without its terminator.
fn line_text<'a>(text: &'a str, starts: &[usize], idx: usize) -> &'a str {
    let from = starts[idx];
    let to = starts.get(idx + 1).map_or(text.len(), |&s| s - 1);
    text[from..to].trim_end_matches('\r')
}

/// Preview the matched construct's first line. ast-grep reports byte ranges
/// that often span many lines, so the only work here is converting to the
/// character offsets the shared windowing expects and clamping a multi-line
/// match to its first line; the windowing itself is the lexical tier's, so
/// both tiers' previews are shaped identically.
pub(crate) fn preview_of(
    text: &str,
    starts: &[usize],
    start_byte: usize,
    end_byte: usize,
    max_chars: usize,
) -> (String, Vec<(usize, usize)>) {
    let idx = starts
        .partition_point(|&s| s <= start_byte)
        .saturating_sub(1);
    let line = line_text(text, starts, idx);
    let line_start = starts[idx];
    let match_start_c = text[line_start..start_byte].chars().count();
    let line_end_byte = line_start + line.len();
    let match_end_c = match_start_c
        + text[start_byte..end_byte.min(line_end_byte).max(start_byte)]
            .chars()
            .count();
    let span = (match_start_c, match_end_c);
    build_preview(line, &[span], span, max_chars)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::Duration;

    fn caps() -> StructuralCaps {
        StructuralCaps {
            deadline: None,
            max_preview_chars: 200,
            parse_cap: 2_000,
        }
    }

    fn write(root: &Path, rel: &str, content: &str) {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    fn only(rel: &str, lang: SupportLang) -> Vec<(String, SupportLang)> {
        vec![(rel.to_string(), lang)]
    }

    #[test]
    fn structural_patterns_cover_every_shipped_grammar_and_extension() {
        for capability in crate::capabilities() {
            for extension in capability.extensions {
                // Each advertised extension must exercise a real syntax pattern.
                // JSX fixtures require the dialect instead of ordinary JavaScript syntax.
                let (token, source, pattern, negative, kind) =
                    match (capability.grammar, *extension) {
                        ("typescript", "tsx") | ("javascript", "jsx") => (
                            if *extension == "tsx" {
                                "typescriptreact"
                            } else {
                                "javascriptreact"
                            },
                            "const view = (\n    <Marker value={value} />\n);\n",
                            "<Marker value={$VALUE} />",
                            "<Other value={$VALUE} />",
                            "jsx_self_closing_element",
                        ),
                        ("rust", _) => (
                            "rust",
                            "fn main() {\n    marker(value);\n}\n",
                            "marker($ARG)",
                            "other($ARG)",
                            "call_expression",
                        ),
                        ("typescript", _) => (
                            "typescript",
                            "function main() {\n    marker(value);\n}\n",
                            "marker($ARG)",
                            "other($ARG)",
                            "call_expression",
                        ),
                        ("javascript", _) => (
                            "javascript",
                            "function main() {\n    marker(value);\n}\n",
                            "marker($ARG)",
                            "other($ARG)",
                            "call_expression",
                        ),
                        ("csharp", _) => (
                            "csharp",
                            "class Sample { void Main() {\n    marker(value);\n} }\n",
                            "marker($ARG)",
                            "other($ARG)",
                            "invocation_expression",
                        ),
                        ("python", _) => (
                            "python",
                            "def main():\n    marker(value)\n",
                            "marker($ARG)",
                            "other($ARG)",
                            "call",
                        ),
                        ("go", _) => (
                            "go",
                            "package sample; func main() {\n    marker(value)\n}\n",
                            "marker($ARG)",
                            "other($ARG)",
                            "call_expression",
                        ),
                        ("java", _) => (
                            "java",
                            "class Sample { void main() {\n    marker(value);\n} }\n",
                            "marker($ARG)",
                            "other($ARG)",
                            "method_invocation",
                        ),
                        ("ruby", _) => (
                            "ruby",
                            "def main\n    marker(value)\nend\n",
                            "marker($ARG)",
                            "other($ARG)",
                            "call",
                        ),
                        // Markdown requires a newline to parse the whole heading.
                        // The second heading catches marker-only pattern matches.
                        ("markdown", _) => (
                            "markdown",
                            "\n# Needle\n\nBody.\n\n# Different\n",
                            "# Needle\n",
                            "# Other\n",
                            "atx_heading",
                        ),
                        _ => panic!(
                            "Add a structural fixture for {} .{extension}",
                            capability.grammar
                        ),
                    };
                let lang = crate::grammar_for(token).expect("advertised grammar must resolve");
                let dir = tempfile::tempdir().unwrap();
                let rel = format!("fixture.{extension}");
                write(dir.path(), &rel, source);
                assert!(compiles(pattern, lang), "{rel}: positive pattern");
                assert!(compiles(negative, lang), "{rel}: negative pattern");
                let out = search(dir.path(), &only(&rel, lang), pattern, None, 0, 20, &caps());
                assert!(!out.partial, "{rel}");
                assert_eq!(out.scanned_files, 1, "{rel}");
                assert_eq!(out.total, 1, "{rel}");
                let found = &out.window[0];
                assert_eq!(found.path, rel);
                assert_eq!(
                    (found.line, found.column),
                    (2, if token == "markdown" { 1 } else { 5 }),
                    "{rel}"
                );
                assert_eq!(found.node_kind, kind, "{rel}");
                let absent = search(
                    dir.path(),
                    &only(&rel, lang),
                    negative,
                    None,
                    0,
                    20,
                    &caps(),
                );
                assert!(!absent.partial, "{rel}");
                assert_eq!(absent.scanned_files, 1, "{rel}");
                assert_eq!(absent.total, 0, "{rel}: a different node must not match");
            }
        }
    }

    #[test]
    fn finds_rust_functions_with_metavariables() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(
            root,
            "src/main.rs",
            "fn main() {\n    handle_request();\n}\n\nfn handle_request() {}\n",
        );

        let out = search(
            root,
            &only("src/main.rs", SupportLang::Rust),
            "fn $NAME() { $$$ }",
            None,
            0,
            50,
            &caps(),
        );

        assert!(compiles("fn $NAME() { $$$ }", SupportLang::Rust));
        assert_eq!(out.total, 2, "both fn items match");
        assert!(!out.partial);
        assert_eq!(out.window[0].line, 1, "1-based line");
        assert_eq!(out.window[0].column, 1, "1-based column");
        assert_eq!(out.window[0].node_kind, "function_item");
        assert_eq!(out.window[0].preview, "fn main() {");
        assert_eq!(out.window[1].line, 5);
    }

    /// The fixture from issue #420, where no pattern matched a C# member.
    const CSHARP_MEMBERS: &str = r#"namespace Demo
{
    public class Widget
    {
        public void Reset() { Log("reset"); }
        public void Configure(int size) { Log(size); }
        private int _count;
        public int Size { get; set; }
    }
}
"#;

    fn csharp_total(pattern: &str) -> usize {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "Widget.cs", CSHARP_MEMBERS);
        search(
            dir.path(),
            &only("Widget.cs", SupportLang::CSharp),
            pattern,
            None,
            0,
            50,
            &caps(),
        )
        .total
    }

    /// Issue #420: whole types matched, expressions matched, and no member ever
    /// did. A C# member is not valid at the grammar's root — the pattern parsed
    /// as a top-level statement and so matched no declaration in any file.
    #[test]
    fn a_csharp_member_pattern_matches_the_member() {
        assert_eq!(csharp_total("public void $NAME() { $$$ }"), 1, "method");
        assert_eq!(
            csharp_total("public void $NAME($$$) { $$$ }"),
            2,
            "both methods, whatever their parameters"
        );
        assert_eq!(
            csharp_total("public void Reset() { $$$ }"),
            1,
            "a member copied verbatim out of the file"
        );
        assert_eq!(csharp_total("private int $F;"), 1, "field");
        assert_eq!(
            csharp_total("public int $P { get; set; }"),
            1,
            "a property does not even compile standalone, so it used to degrade"
        );
    }

    /// The wrapper is an addition, never a replacement. Wrapped in a class,
    /// each of these stops matching what it matched before — a type is no
    /// longer top-level, and `Log($A)` reads as a constructor.
    #[test]
    fn wrapping_never_costs_the_standalone_reading() {
        assert_eq!(csharp_total("public class $C { $$$ }"), 1, "the type");
        assert_eq!(
            csharp_total("namespace $N { public class $C { $$$ } }"),
            1,
            "a nested construct written from the root"
        );
        assert_eq!(csharp_total("Log($A)"), 2, "the calls, not a constructor");
    }

    /// The guard that keeps `Log($A)` honest, stated as the rule rather than
    /// the symptom: a pattern the grammar read as a complete expression is not
    /// a misread member, so it gets no wrapper. Without this, `Log($A)` also
    /// compiles as a `constructor_declaration` and would match the constructor
    /// of a class called `Log` — a wrong answer rather than a missing one.
    #[test]
    fn a_complete_expression_gets_no_member_wrapper() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "Log.cs",
            "public class Log\n{\n    public Log(int n) { }\n}\n",
        );
        let out = search(
            dir.path(),
            &only("Log.cs", SupportLang::CSharp),
            "Log($A)",
            None,
            0,
            50,
            &caps(),
        );
        assert_eq!(
            out.total, 0,
            "a call pattern must not match a constructor declaration"
        );
    }

    /// Not every zero is a bug, and this one is ast-grep's semantics: a pattern
    /// matches a node's whole shape, so a body written with one member matches
    /// only a body of exactly one. The remedy is the `$$$` sibling form, which
    /// the zero-hit hint names. Pinned because it is the difference between the
    /// tier being wrong and the caller's pattern being over-specified.
    #[test]
    fn naming_one_member_of_a_body_still_matches_only_that_exact_body() {
        assert_eq!(
            csharp_total("public class $C { public void Reset() { $$$ } }"),
            0
        );
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "one.rs",
            "impl W { fn a(&self) {} fn b(&self) {} }\n",
        );
        let sibling = search(
            dir.path(),
            &only("one.rs", SupportLang::Rust),
            "impl $T { $$$ fn $NAME(&self) { $$$ } $$$ }",
            None,
            0,
            50,
            &caps(),
        );
        assert_eq!(sibling.total, 1, "the $$$ sibling form does match");
    }

    /// The member kinds beyond a method: each is a distinct grammar kind, and
    /// one missing from the allowlist is a member that silently matches nothing.
    #[test]
    fn the_other_csharp_member_kinds_match_too() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "Money.cs",
            "public class Money\n{\n    public static implicit operator decimal(Money m) { return 0m; }\n\
             \n    public static Money operator +(Money a, Money b) { return a; }\n\
             \n    public event System.EventHandler Changed;\n\
             \n    public int this[int i] { get { return i; } }\n}\n",
        );
        let files = only("Money.cs", SupportLang::CSharp);
        for (pattern, what) in [
            (
                "public static implicit operator decimal($$$) { $$$ }",
                "conversion operator",
            ),
            ("public static Money operator +($$$) { $$$ }", "operator"),
            ("public int this[int $I] { $$$ }", "indexer"),
        ] {
            let out = search(dir.path(), &files, pattern, None, 0, 50, &caps());
            assert_eq!(out.total, 1, "{what}: {pattern}");
        }
    }

    /// A pattern written for another grammar must still not compile here.
    ///
    /// Read as C#, `impl $T { $$$ }` is a property called `$T` of type `impl` —
    /// structurally valid and entirely wrong. Letting the wrapper admit it would
    /// replace the `does not compile for csharp` disclosure with an
    /// exhaustive-looking empty answer over the C# files, which is the failure
    /// issue #420 is about, pointed the other way.
    #[test]
    fn a_pattern_for_another_grammar_still_does_not_compile() {
        assert!(
            !compiles("impl $T { $$$ }", SupportLang::CSharp),
            "a Rust impl is not a C# member"
        );
        assert!(
            !compiles("def $F($$$): $$$", SupportLang::CSharp),
            "nor is a Python def"
        );
        assert!(compiles("impl $T { $$$ }", SupportLang::Rust), "still Rust");
        // Not every cross-grammar pattern is caught, and this one predates the
        // wrapper: `fn $NAME(&self) { $$$ }` is a *standalone* C# local function
        // whose return type is `fn`, so it compiles on the path this change does
        // not touch. The wrapper does not make it worse — it is refused one,
        // because the `&` is a recovery the placeholders do not explain.
        assert!(compiles("fn $NAME(&self) { $$$ }", SupportLang::CSharp));
    }

    /// Java's grammar reads a method at its root, so methods always worked;
    /// its fields did not, and they take the same wrapper as C#.
    #[test]
    fn java_fields_take_the_wrapper_and_methods_did_not_need_it() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "Widget.java",
            "package demo;\npublic class Widget {\n    public void reset() { }\n    private int n;\n}\n",
        );
        let files = only("Widget.java", SupportLang::Java);
        let method = search(
            dir.path(),
            &files,
            "public void $NAME() { $$$ }",
            None,
            0,
            50,
            &caps(),
        );
        assert_eq!(method.total, 1, "method");
        let field = search(dir.path(), &files, "private int $F;", None, 0, 50, &caps());
        assert_eq!(field.total, 1, "field");
    }

    /// A node both readings match is one match, reported under the kind the
    /// caller's own pattern names.
    #[test]
    fn one_node_is_one_match_however_many_readings_reach_it() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "Local.cs",
            "public class Host\n{\n    void Outer() { void Inner() { } Inner(); }\n}\n",
        );
        let out = search(
            dir.path(),
            &only("Local.cs", SupportLang::CSharp),
            "void $NAME() { $$$ }",
            None,
            0,
            50,
            &caps(),
        );
        // `Outer` as a method_declaration and `Inner` as a local function: two
        // distinct nodes, neither counted twice.
        assert_eq!(out.total, 2, "got {:?}", out.window);
        let kinds: Vec<&str> = out.window.iter().map(|m| m.node_kind.as_str()).collect();
        assert_eq!(kinds, ["method_declaration", "local_function_statement"]);
    }

    #[test]
    fn error_node_pattern_is_rejected() {
        // `123+` parses as an `ERROR` node: `try_new` returns `Ok`, but the
        // failure shows up only via `has_error`. `compiles` must reject it so
        // the tool degrades to a literal search instead of the native tier
        // claiming an (empty) structural answer — and `search` must not match
        // on it even with an in-scope file that contains the text.
        assert!(!compiles("123+", SupportLang::Tsx), "ERROR-node pattern");
        assert!(compiles("function $F() { $$$ }", SupportLang::Tsx));

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "a.ts", "const x = 123 + 4;\n");
        let out = search(
            root,
            &only("a.ts", SupportLang::TypeScript),
            "123+",
            None,
            0,
            50,
            &caps(),
        );
        assert_eq!(out.total, 0, "an ERROR-node pattern matches nothing");
        assert!(!out.partial, "rejecting the pattern is not a partial scan");
    }

    #[test]
    fn typescript_tsx_and_csharp_grammars_answer() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(
            root,
            "app.ts",
            "export function handleRequest(req: Request) {\n  return req;\n}\n",
        );
        write(
            root,
            "view.tsx",
            "function View() {\n  return <div className=\"x\">hi</div>;\n}\n",
        );
        write(
            root,
            "Program.cs",
            "class Program {\n    static void Main() { Run(); }\n}\n",
        );

        let ts = search(
            root,
            &only("app.ts", SupportLang::TypeScript),
            "function $NAME($$$) { $$$ }",
            None,
            0,
            50,
            &caps(),
        );
        assert_eq!(ts.total, 1, "typescript function found");
        assert_eq!(ts.window[0].line, 1);

        // The plain TypeScript grammar rejects JSX; .tsx must use the Tsx dialect.
        let tsx = search(
            root,
            &only("view.tsx", SupportLang::Tsx),
            "function $NAME() { $$$ }",
            None,
            0,
            50,
            &caps(),
        );
        assert_eq!(tsx.total, 1, "tsx function with JSX body found");

        // NOTE: ast-grep parses a pattern standalone, so it must be valid at the
        // grammar's root. `class $NAME { $$$ }` is; a bare `void $NAME() {…}` is
        // not (C# parses it as a local function, which never matches the
        // method_declaration inside a class). Callers get a hint about this on a
        // zero-match structural answer.
        let cs = search(
            root,
            &only("Program.cs", SupportLang::CSharp),
            "class $NAME { $$$ }",
            None,
            0,
            50,
            &caps(),
        );
        assert_eq!(cs.total, 1, "csharp class found");
        assert_eq!(cs.window[0].line, 1);
        assert_eq!(cs.window[0].node_kind, "class_declaration");
    }

    #[test]
    fn a_pattern_matching_one_grammar_leaves_the_other_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "a.rs", "fn handle_request() {}\n");
        write(root, "B.cs", "class B { void HandleRequest() {} }\n");

        // Rust syntax over a mixed scope: the C# file simply yields nothing —
        // never an error, and the rust answer still stands (invariant 7).
        let out = search(
            root,
            &[
                ("a.rs".to_string(), SupportLang::Rust),
                ("B.cs".to_string(), SupportLang::CSharp),
            ],
            "fn $NAME() {}",
            None,
            0,
            50,
            &caps(),
        );
        assert_eq!(out.total, 1);
        assert_eq!(out.window[0].path, "a.rs");
    }

    #[test]
    fn prefilter_token_gates_which_files_are_parsed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // Both would match the pattern shape; only one carries the token.
        write(root, "with.rs", "fn handle_request() {}\n");
        write(root, "without.rs", "fn other() {}\n");

        let files = [
            ("with.rs".to_string(), SupportLang::Rust),
            ("without.rs".to_string(), SupportLang::Rust),
        ];
        let out = search(
            root,
            &files,
            "fn handle_request() {}",
            Some("handle_request"),
            0,
            50,
            &caps(),
        );

        assert_eq!(
            out.total, 1,
            "only the token-bearing file is parsed and matched"
        );
        assert_eq!(out.window[0].path, "with.rs");
    }

    #[test]
    fn a_wrong_prefilter_token_would_silently_drop_matches() {
        // The prefilter is the one part of this engine that can lose a true
        // match rather than merely slow things down, so pin both directions:
        // a token the source really must contain gates correctly, and a token
        // it need not contain (e.g. a metavariable name misread as text) makes
        // a real match vanish. The router's mask_metavariables is what keeps
        // the caller from ever passing the latter.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "a.rs", "fn compute(n: i32) -> i32 { n }\n");
        let files = only("a.rs", SupportLang::Rust);
        let pattern = "fn $NAME($$$ARGS) -> i32 { $$$ }";

        assert_eq!(
            search(root, &files, pattern, None, 0, 50, &caps()).total,
            1,
            "the pattern genuinely matches"
        );
        assert_eq!(
            search(root, &files, pattern, Some("compute"), 0, 50, &caps()).total,
            1,
            "a token the match really contains keeps it"
        );
        assert_eq!(
            search(root, &files, pattern, Some("ARGS"), 0, 50, &caps()).total,
            0,
            "a token from the pattern's metavariable would drop it — the match \
             is gone with no error and no partial flag, which is why the caller \
             must never derive one"
        );
    }

    #[test]
    fn the_node_walk_returns_exactly_what_find_all_returns() {
        // `search` spells `find_all` out — dfs, kind prefilter, match test — so
        // it can read the deadline per node rather than per match. That copy is
        // the one place this tier can drift from ast-grep without failing a
        // behavior test, so count both ways and require the same answer.
        // The patterns cover both prefilter branches: a named construct narrows
        // to a kind set, a bare metavariable pattern narrows to nothing.
        let dir = tempfile::tempdir().unwrap();
        let src = "\
struct A;
impl A {
    fn one(&self) -> u32 { 1 }
    fn two(&self, x: u32) -> u32 { x + 1 }
}
fn free(a: u32, b: u32) -> u32 { a + b }
fn nested() { fn inner() -> u32 { 2 } let _ = inner(); }
";
        write(dir.path(), "a.rs", src);
        let ast = crate::parse_within(src, SupportLang::Rust, None).unwrap();

        for pattern in [
            "fn $NAME($$$) -> u32 { $$$ }",
            "fn $NAME() { $$$ }",
            "$A + $B",
            "impl $T { $$$ }",
            "fn $NAME(&self) -> u32 { $$$ }",
            "$ANY",
        ] {
            let pats = compile_pattern(pattern, SupportLang::Rust)
                .unwrap_or_else(|| panic!("{pattern} must compile"));
            // Rust has no member wrapper, so the oracle is the one reading.
            assert_eq!(pats.len(), 1, "{pattern} should compile to one variant");
            let expected = ast.root().find_all(&pats[0]).count();
            let out = search(
                dir.path(),
                &only("a.rs", SupportLang::Rust),
                pattern,
                None,
                0,
                50,
                &caps(),
            );
            assert!(
                expected > 0,
                "{pattern} matches nothing, so it proves nothing"
            );
            assert_eq!(out.total, expected, "total for pattern {pattern}");
        }
    }

    #[test]
    fn a_deep_page_still_stops_at_the_deadline() {
        // Raising the cap by `skip` removed the only bound the match loop had.
        // A file with many matching nodes could then outlast the budget, so the
        // walk carries its own clock.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let body: String = (0..20_000)
            .map(|i| {
                format!(
                    "fn f{i}() {{}}
"
                )
            })
            .collect();
        write(root, "many.rs", &body);
        let files = only("many.rs", SupportLang::Rust);

        let out = search(
            root,
            &files,
            "fn $NAME() {}",
            None,
            19_000,
            10,
            &StructuralCaps {
                deadline: Some(Instant::now()),
                ..caps()
            },
        );

        assert!(out.partial, "an expired budget marks the answer partial");
        assert_eq!(
            out.stop.as_ref().map(|s| s.reason),
            Some(StopReason::Budget),
            "the budget stopped it, not the cap: {:?}",
            out.stop
        );
    }

    #[test]
    fn a_large_file_overrunning_the_deadline_mid_scan_is_reported_partial() {
        // Completeness contract: a scan that exceeds its budget is partial,
        // never exhaustive — including when the overrun lands inside the only
        // file, past the last top-of-loop deadline check. The pattern matches
        // nothing, so `find_all`'s per-match body never runs and only a
        // post-file guard can notice; the parse of tens of thousands of
        // functions dwarfs the 1ms budget, so which guard fires is machine-
        // dependent but the result is not. Un-guarded, the loop exits clean and
        // reports exhaustive over a scan that blew its deadline.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let body: String = (0..40_000).map(|i| format!("fn f{i}() {{}}\n")).collect();
        write(root, "huge.rs", &body);

        let out = search(
            root,
            &only("huge.rs", SupportLang::Rust),
            "struct $NAME { $$$ }", // compiles for rust; matches nothing here
            None,
            0,
            50,
            &StructuralCaps {
                deadline: Some(Instant::now() + Duration::from_millis(1)),
                ..caps()
            },
        );
        assert_eq!(out.total, 0, "the pattern matches nothing in this file");
        assert!(
            out.partial,
            "an over-budget scan is partial even when a single file overruns it"
        );
    }

    #[test]
    fn parse_cap_marks_partial() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "a.rs", "fn a() {}\n");
        write(root, "b.rs", "fn b() {}\n");

        let out = search(
            root,
            &[
                ("a.rs".to_string(), SupportLang::Rust),
                ("b.rs".to_string(), SupportLang::Rust),
            ],
            "fn $NAME() {}",
            None,
            0,
            50,
            &StructuralCaps {
                parse_cap: 1,
                ..caps()
            },
        );
        assert!(out.partial, "hitting the parse cap is reported");
        assert_eq!(out.total, 1);
    }

    #[test]
    fn columns_are_character_based_not_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // Multi-byte chars before the match: a byte column would over-count.
        write(root, "u.rs", "// héllo wörld ✨\nfn tail() {}\n");

        let out = search(
            root,
            &only("u.rs", SupportLang::Rust),
            "fn $NAME() {}",
            None,
            0,
            50,
            &caps(),
        );
        assert_eq!(out.total, 1);
        assert_eq!(out.window[0].line, 2);
        assert_eq!(out.window[0].column, 1);

        // And within a line: the match starts after multi-byte text. Each ✨ is
        // 3 bytes, so a byte-based column would report 30 here, not 24.
        let line = "const S: &str = \"✨✨✨\"; fn tail() {}";
        write(root, "v.rs", &format!("{line}\n"));
        let out = search(
            root,
            &only("v.rs", SupportLang::Rust),
            "fn $NAME() {}",
            None,
            0,
            50,
            &caps(),
        );
        assert_eq!(out.total, 1);
        let byte_column = line.find("fn tail").unwrap() + 1;
        assert_eq!(byte_column, 30, "the byte offset a naive impl would report");
        assert_eq!(
            out.window[0].column, 24,
            "character column, not the larger byte offset"
        );
    }

    #[test]
    fn binary_and_unreadable_files_never_break_the_scan() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("blob.rs"), b"fn a() {}\x00\x00").unwrap();
        write(root, "ok.rs", "fn ok() {}\n");

        let out = search(
            root,
            &[
                ("blob.rs".to_string(), SupportLang::Rust),
                ("missing.rs".to_string(), SupportLang::Rust),
                ("ok.rs".to_string(), SupportLang::Rust),
            ],
            "fn $NAME() {}",
            None,
            0,
            50,
            &caps(),
        );
        assert_eq!(
            out.total, 1,
            "binary skipped, missing skipped, real file answered"
        );
        assert_eq!(out.window[0].path, "ok.rs");
        assert!(
            out.partial,
            "the unreadable file voids the completeness promise"
        );
    }
}
