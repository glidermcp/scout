//! Diff → declarations: the structural half of the review primitive
//! (review-primitives.md FR1). Given changed *line* ranges over one snapshot of a
//! file, return the **declarations that own the changed lines** — not the lines —
//! plus the nearest externally-addressable ancestor of each.
//!
//! Resolution is **per line** (review-primitives.md §FR1: "the innermost
//! declaration containing the line"). A hunk that spans two functions resolves to
//! both; a hunk that edits an indented signature resolves to that declaration and
//! not its container, because a line index — not a byte offset — decides
//! containment, so the leading indentation the line shares with its parent never
//! pulls the answer up. The tool layer (`scout-server`) supplies the file text and
//! ranges, parses each file snapshot once, classifies added/removed/unknown across
//! the two sides, and pages.

use crate::decl::{Declaration, declarations_reviewed};
use ast_grep_language::SupportLang;
use std::ops::Range;

/// A changed span, in **0-based half-open lines** `[start, end)`. A hunk that
/// touches lines 10–12 (1-based, inclusive) is `LineRange { start: 9, end: 12 }`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineRange {
    pub start: usize,
    pub end: usize,
}

/// A declaration a changed range resolves to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Covered {
    /// The innermost declaration owning a changed line — what a reviewer reads.
    pub innermost: Declaration,
    /// The nearest externally-addressable ancestor, present **only when it differs
    /// from `innermost`** (i.e. `innermost` is a local nested in a callable). What
    /// impact analysis keys on. Never the whole ancestor chain.
    pub addressable_ancestor: Option<Declaration>,
}

/// Every declaration in one file snapshot, review-flavoured (object-literal
/// property functions and setext headings included). The tool parses each snapshot
/// once with this and feeds the list to [`cover`] and [`qualified_name`].
pub fn declarations_of(text: &str, lang: SupportLang) -> Vec<Declaration> {
    declarations_reviewed(text, lang)
}

/// The same, but abandoning the parse at `deadline`; `None` means the parse ran out
/// of time and the caller must disclose the snapshot as unread (review round-8 #1).
pub fn declarations_of_within(
    text: &str,
    lang: SupportLang,
    deadline: Option<std::time::Instant>,
) -> Option<Vec<Declaration>> {
    crate::decl::declarations_reviewed_within(text, lang, deadline)
}

/// Kinds whose *nested* declarations are locals — a body that can hold a local
/// function or type, so what nests inside is not reachable from outside. Beyond the
/// plain callables this includes C# `property` and `event` accessors, whose getters
/// and adders hold locals. Everything else (class, struct, enum, interface, module,
/// markdown section, …) is a container whose members *are* externally addressable.
fn is_callable(kind: &str) -> bool {
    matches!(
        kind,
        "function" | "method" | "singleton_method" | "property" | "event"
    )
}

/// Byte offset of the start of each line, plus a trailing sentinel at `text.len()`.
fn line_starts(text: &str) -> Vec<usize> {
    let mut starts = vec![0usize];
    for (i, b) in text.bytes().enumerate() {
        if b == b'\n' {
            starts.push(i + 1);
        }
    }
    starts.push(text.len());
    starts
}

/// The 0-based line a byte offset falls on: the last line whose start is `<= byte`.
fn line_of(starts: &[usize], byte: usize) -> usize {
    starts.partition_point(|&s| s <= byte).saturating_sub(1)
}

/// A declaration's line span as **0-based half-open** `[start_line, end_line)`.
fn decl_lines(starts: &[usize], bytes: &Range<usize>) -> (usize, usize) {
    let start = line_of(starts, bytes.start);
    // The declaration ends at its closing token; `bytes.end` is exclusive, so the
    // last content byte is `end - 1`. A zero-width range degenerates to its start.
    let last = bytes.end.saturating_sub(1).max(bytes.start);
    (start, line_of(starts, last) + 1)
}

/// Does `outer` strictly contain `inner` (properly larger, both bounds enclosing)?
fn contains_strict(outer: &Range<usize>, inner: &Range<usize>) -> bool {
    outer.start <= inner.start
        && inner.end <= outer.end
        && (outer.end - outer.start) > (inner.end - inner.start)
}

/// The declarations owning the changed lines: for **each** changed line the
/// innermost declaration(s) containing it, unioned over the ranges. Two disjoint
/// siblings on one dense line both resolve; a container is reported only for a line
/// no nested declaration owns. Each carries its nearest externally-addressable
/// ancestor. Deterministic order: by innermost byte start.
///
/// `decls` is a single parse of `text` from [`declarations_of`]; `cover` never
/// parses, so the tool can call it per range set without re-parsing the file.
pub fn cover(text: &str, decls: &[Declaration], ranges: &[LineRange]) -> Vec<Covered> {
    touched_indices(text, decls, ranges)
        .into_iter()
        .map(|i| Covered {
            innermost: decls[i].clone(),
            addressable_ancestor: addressable_ancestor(decls, i),
        })
        .collect()
}

/// The indices into `decls` of the declarations the ranges touch — for each changed
/// line the innermost declaration(s) containing it, unioned, in document (byte-start)
/// order. This is [`cover`]'s core; the tool layer uses the indices to line touched
/// declarations up against a file's full declaration list without re-parsing.
///
/// A declaration is touched iff it *owns* a changed line: a line inside its span that
/// none of its nested declarations covers. Two disjoint declarations on one dense
/// line are siblings, so each owns that line and both report. The work scales with
/// declarations and changed lines, not their product: the nesting is built once as a
/// tree (a stack sweep over declarations sorted outer-first), and each declaration's
/// owned line gaps are probed against the sorted changed lines by binary search.
pub fn touched_indices(text: &str, decls: &[Declaration], ranges: &[LineRange]) -> Vec<usize> {
    if decls.is_empty() {
        return Vec::new();
    }
    // Changed lines, sorted and deduplicated, for binary-search membership.
    let mut changed: Vec<usize> = ranges.iter().flat_map(|r| r.start..r.end).collect();
    changed.sort_unstable();
    changed.dedup();
    if changed.is_empty() {
        return Vec::new();
    }
    let hits = |lo: usize, hi: usize| -> bool {
        let p = changed.partition_point(|&l| l < lo);
        p < changed.len() && changed[p] < hi
    };

    let starts = line_starts(text);
    let spans: Vec<(usize, usize)> = decls
        .iter()
        .map(|d| decl_lines(&starts, &d.byte_range))
        .collect();

    // Each declaration's direct children, from the shared nesting tree.
    let parent = parents(decls);
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); decls.len()];
    for (i, &p) in parent.iter().enumerate() {
        if let Some(p) = p {
            children[p].push(i);
        }
    }

    // A declaration owns a changed line where its span is not covered by a child.
    let mut reported: Vec<usize> = Vec::new();
    for i in 0..decls.len() {
        let (ds, de) = spans[i];
        let mut kids: Vec<(usize, usize)> = children[i].iter().map(|&c| spans[c]).collect();
        kids.sort_unstable();
        let mut cursor = ds;
        let mut owned = false;
        for (cs, ce) in kids {
            let cs = cs.clamp(ds, de);
            if cursor < cs && hits(cursor, cs) {
                owned = true;
                break;
            }
            cursor = cursor.max(ce.min(de));
            if cursor >= de {
                break;
            }
        }
        if !owned && cursor < de && hits(cursor, de) {
            owned = true;
        }
        if owned {
            reported.push(i);
        }
    }
    reported.sort_by_key(|&i| decls[i].byte_range.start);
    reported
}

/// Each declaration's direct parent (the nearest strictly-containing declaration), or
/// `None` for a top-level one, parallel to `decls`. A stack sweep over declarations
/// sorted start-ascending then end-descending — a container is seen before what it
/// contains, and the top of the stack is the nearest enclosing declaration. `O(n log
/// n)`. Shared by [`touched_indices`] and [`qualified_names`].
pub fn parents(decls: &[Declaration]) -> Vec<Option<usize>> {
    let mut order: Vec<usize> = (0..decls.len()).collect();
    order.sort_by(|&a, &b| {
        decls[a]
            .byte_range
            .start
            .cmp(&decls[b].byte_range.start)
            .then(decls[b].byte_range.end.cmp(&decls[a].byte_range.end))
    });
    let mut parent = vec![None; decls.len()];
    let mut stack: Vec<usize> = Vec::new();
    for &i in &order {
        while let Some(&top) = stack.last() {
            if contains_strict(&decls[top].byte_range, &decls[i].byte_range) {
                parent[i] = Some(top);
                break;
            }
            stack.pop();
        }
        stack.push(i);
    }
    parent
}

/// The qualified name of **every** declaration, in one pass over the nesting tree —
/// `O(n log n)` rather than the `O(n²)` of [`qualified_name`] per declaration. Each is
/// its parent's qualified name plus its own name; parents are processed first, so the
/// parent's name is ready (review round-8 #4).
pub fn qualified_names(decls: &[Declaration]) -> Vec<String> {
    let parent = parents(decls);
    let mut order: Vec<usize> = (0..decls.len()).collect();
    order.sort_by(|&a, &b| {
        decls[a]
            .byte_range
            .start
            .cmp(&decls[b].byte_range.start)
            .then(decls[b].byte_range.end.cmp(&decls[a].byte_range.end))
    });
    let mut names = vec![String::new(); decls.len()];
    for &i in &order {
        let own = decls[i].name.as_deref().unwrap_or("{anon}");
        names[i] = match parent[i] {
            Some(p) => format!("{}.{own}", names[p]),
            None => own.to_string(),
        };
    }
    names
}

/// Each declaration's line span as **0-based half-open** `[start_line, end_line)`,
/// parallel to `decls`. Computed once so the tool can test a range against a
/// declaration's lines (e.g. per-hunk coverage) without re-running [`touched_indices`].
pub fn line_spans(text: &str, decls: &[Declaration]) -> Vec<(usize, usize)> {
    let starts = line_starts(text);
    decls
        .iter()
        .map(|d| decl_lines(&starts, &d.byte_range))
        .collect()
}

/// The **index** of the nearest externally-addressable ancestor of a declaration,
/// found by its byte range within `decls`. `None` if `target` is not one of `decls`,
/// or is itself addressable. Returning the index lets the tool read the ancestor's
/// line span (parallel to `decls`) without re-deriving it.
pub fn addressable_ancestor_of(decls: &[Declaration], target: &Declaration) -> Option<usize> {
    let i = decls
        .iter()
        .position(|d| d.byte_range == target.byte_range)?;
    addressable_ancestor_index(decls, i)
}

/// The nearest externally-addressable ancestor of `decls[i]`, cloned, or `None` when
/// the declaration is itself addressable.
fn addressable_ancestor(decls: &[Declaration], i: usize) -> Option<Declaration> {
    addressable_ancestor_index(decls, i).map(|j| decls[j].clone())
}

/// The index of the nearest externally-addressable ancestor of `decls[i]`. The
/// ancestors form a chain (each contains the next), so the answer is the **outermost
/// callable** in that chain: a method inside a local class inside a function is
/// unreachable from outside, and its addressable ancestor is the function, not the
/// class one level up.
fn addressable_ancestor_index(decls: &[Declaration], i: usize) -> Option<usize> {
    let inner = &decls[i].byte_range;
    let mut chain: Vec<usize> = (0..decls.len())
        .filter(|&j| j != i && contains_strict(&decls[j].byte_range, inner))
        .collect();
    // Innermost ancestor first, outermost last.
    chain.sort_by_key(|&j| decls[j].byte_range.end - decls[j].byte_range.start);
    chain
        .iter()
        .rposition(|&j| is_callable(decls[j].kind))
        .map(|pos| chain[pos])
}

/// The dotted chain of declaration names containing `target`, ending in its own
/// name — `S` + `m` for a method, `A` + `run` and `B` + `run` for two same-named
/// methods in different types. Anonymous links read `{anon}`. This separates
/// sibling declarations that share a bare name, so classification never merges
/// `A.run` with `B.run`. `target` must be one of `decls`.
pub fn qualified_name(decls: &[Declaration], target: &Declaration) -> String {
    let mut chain: Vec<&Declaration> = decls
        .iter()
        .filter(|d| contains_strict(&d.byte_range, &target.byte_range))
        .collect();
    // Ascending by size = innermost ancestor first; reverse to outermost-first.
    chain.sort_by_key(|d| d.byte_range.end - d.byte_range.start);
    let mut parts: Vec<&str> = chain
        .iter()
        .rev()
        .map(|d| d.name.as_deref().unwrap_or("{anon}"))
        .collect();
    parts.push(target.name.as_deref().unwrap_or("{anon}"));
    parts.join(".")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decls(text: &str, lang: SupportLang) -> Vec<Declaration> {
        declarations_of(text, lang)
    }

    fn cover_line(text: &str, lang: SupportLang, line0: usize) -> Vec<Covered> {
        let d = decls(text, lang);
        cover(
            text,
            &d,
            &[LineRange {
                start: line0,
                end: line0 + 1,
            }],
        )
    }

    #[test]
    fn a_line_in_a_method_returns_the_method_not_the_class() {
        let src = "struct S;\nimpl S {\n    fn m(&self) {\n        let x = 1;\n    }\n}\n";
        let c = cover_line(src, SupportLang::Rust, 3);
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].innermost.kind, "method");
        assert_eq!(c[0].innermost.name.as_deref(), Some("m"));
        assert!(
            c[0].addressable_ancestor.is_none(),
            "a method is itself addressable: {c:?}"
        );
    }

    #[test]
    fn an_edit_to_an_indented_signature_line_lands_on_the_declaration() {
        // The indentation trap: the signature line's column-0 byte is before the
        // `fn` token, so byte containment would miss `m`. Line containment does not.
        let src = "struct S;\nimpl S {\n    fn m(&self) {\n        let x = 1;\n    }\n}\n";
        let c = cover_line(src, SupportLang::Rust, 2); // the `    fn m(&self) {` line
        assert_eq!(
            c.len(),
            1,
            "the signature line resolves to exactly m: {c:?}"
        );
        assert_eq!(c[0].innermost.name.as_deref(), Some("m"));
    }

    #[test]
    fn a_range_spanning_two_functions_returns_both() {
        // A single hunk that edits the tail of `f` and the head of `g` owns lines in
        // each; both are reported, never their (absent) common container.
        let src = "fn f() {\n    a();\n}\nfn g() {\n    b();\n}\n";
        let d = decls(src, SupportLang::Rust);
        let c = cover(src, &d, &[LineRange { start: 1, end: 4 }]);
        let names: Vec<_> = c
            .iter()
            .filter_map(|c| c.innermost.name.as_deref())
            .collect();
        assert_eq!(
            names,
            vec!["f", "g"],
            "both functions owned changed lines: {c:?}"
        );
    }

    #[test]
    fn a_line_in_a_local_function_adds_its_addressable_parent() {
        let src = "fn outer() {\n    fn inner() {\n        let y = 2;\n    }\n}\n";
        let c = cover_line(src, SupportLang::Rust, 2);
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].innermost.name.as_deref(), Some("inner"));
        assert_eq!(
            c[0].addressable_ancestor
                .as_ref()
                .and_then(|a| a.name.as_deref()),
            Some("outer")
        );
    }

    #[test]
    fn a_method_in_a_local_type_reports_the_enclosing_function_not_the_type() {
        // review #14: the immediate parent is a non-callable struct, but the struct
        // is itself local to `f`, so the method is unreachable from outside and the
        // addressable ancestor is `f`, walked past the struct.
        let src = "fn f() {\n    struct Local;\n    impl Local {\n        fn m(&self) {\n            let z = 3;\n        }\n    }\n}\n";
        let c = cover_line(src, SupportLang::Rust, 4);
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].innermost.name.as_deref(), Some("m"));
        assert_eq!(
            c[0].addressable_ancestor
                .as_ref()
                .and_then(|a| a.name.as_deref()),
            Some("f"),
            "the enclosing function, not the local struct: {c:?}"
        );
    }

    #[test]
    fn a_local_in_a_property_getter_reports_the_property_as_addressable() {
        // review round-4 #2: the local's nearest enclosing declaration is a C#
        // `property`, a callable scope, so it — not the enclosing class — is the
        // addressable ancestor. Without property in is_callable the local would read
        // as externally addressable.
        let src = "class C {\n    int P {\n        get {\n            int local() { return 1; }\n            return local();\n        }\n    }\n}\n";
        let c = cover_line(src, SupportLang::CSharp, 3);
        let local = c
            .iter()
            .find(|c| c.innermost.name.as_deref() == Some("local"))
            .expect("the local function resolves");
        assert_eq!(
            local
                .addressable_ancestor
                .as_ref()
                .map(|a| (a.kind, a.name.as_deref())),
            Some(("property", Some("P"))),
            "the property is the addressable ancestor, not the class: {c:?}"
        );
    }

    #[test]
    fn an_object_property_function_is_a_reviewed_declaration() {
        // review #10: the chunker omits object-literal property functions as poor
        // boundaries; the review list keeps them, so a change to `send` resolves.
        let src = "const api = {\n    send: () => {\n        go();\n    },\n};\n";
        let c = cover_line(src, SupportLang::JavaScript, 2);
        assert!(
            c.iter()
                .any(|c| c.innermost.name.as_deref() == Some("send")),
            "send resolves in the review list: {c:?}"
        );
    }

    #[test]
    fn qualified_name_prefixes_a_declaration_container() {
        // Where the container is itself a declaration (a module), the name carries
        // it, so same-named siblings in different modules do not group together.
        // (An `impl` block is not a declaration, so two `impl` methods share a bare
        // name — the tool layer keeps them apart by pairing within the group in
        // document order, not by the name.)
        let src = "mod a {\n    fn run() {}\n}\nmod b {\n    fn run() {}\n}\n";
        let d = decls(src, SupportLang::Rust);
        let runs: Vec<&Declaration> = d
            .iter()
            .filter(|x| x.name.as_deref() == Some("run"))
            .collect();
        assert_eq!(runs.len(), 2);
        assert_eq!(qualified_name(&d, runs[0]), "a.run");
        assert_eq!(qualified_name(&d, runs[1]), "b.run");
    }

    #[test]
    fn a_parse_past_its_deadline_yields_none_and_no_deadline_parses() {
        // review round-8 #1: an expired deadline aborts the parse; `None` deadline runs.
        let past = std::time::Instant::now() - std::time::Duration::from_secs(1);
        assert!(declarations_of_within("fn f() {}\n", SupportLang::Rust, Some(past)).is_none());
        assert!(declarations_of_within("fn f() {}\n", SupportLang::Rust, None).is_some());
    }

    #[test]
    fn batch_qualified_names_match_the_single_form() {
        // review round-8 #4: the O(n log n) batch agrees with the per-declaration form.
        let src = "mod a {\n    fn run() {}\n}\nstruct S;\nimpl S {\n    fn m(&self) {}\n}\n";
        let d = decls(src, SupportLang::Rust);
        let batch = qualified_names(&d);
        for (i, decl) in d.iter().enumerate() {
            assert_eq!(batch[i], qualified_name(&d, decl), "decl {i}: {decl:?}");
        }
    }

    #[test]
    fn a_top_level_line_outside_any_declaration_resolves_to_nothing() {
        let src = "use std::io;\n\nfn f() {}\n";
        assert!(cover_line(src, SupportLang::Rust, 0).is_empty());
    }

    #[test]
    fn an_unsupported_language_yields_nothing() {
        let d = decls("anything at all\n", SupportLang::Rust);
        assert!(cover("anything at all\n", &d, &[LineRange { start: 0, end: 1 }]).is_empty());
    }
}
