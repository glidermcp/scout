//! Full-declaration byte ranges — the input to the semantic tier's structural
//! chunker (B4.4).
//!
//! [`symbols`](crate::symbols) records the *name* span of each declaration; a
//! chunker instead wants the *whole* declaration — a function with its body, a
//! struct with its fields — so it can embed one coherent unit. This module
//! reuses the same per-language "what is a declaration" predicate ([`extract`])
//! and adds the missing half: expanding the matched node to its complete source
//! span.
//!
//! That expansion is load-bearing, because the tree-sitter node `extract`
//! matches is often an *inner* node whose range omits exactly the text a natural
//! -language query would search for:
//!
//! - Python `def`/`class` sit inside a `decorated_definition`, so the range
//!   excludes the `@decorator` lines → climb to the wrapper.
//! - TS/JS declarations sit inside an `export_statement` → climb, so `export`
//!   (and `default`/`declare`) is included.
//! - A TS `const foo = () => {}` matches the `variable_declarator`, so the range
//!   excludes `const` → climb to the `lexical_declaration` (and then any export).
//! - Go's `type_spec` excludes the `type` keyword → climb to `type_declaration`.
//! - Doc comments (`///`, `/** JSDoc */`, Go's `//`, C# `///`) and Rust
//!   attributes are preceding *siblings*, not ancestors, so they need a sibling
//!   walk, not a parent climb.
//!
//! Multi-child wrappers (`const a = .., b = ..`; a grouped `type ( A; B )`) are
//! guarded: climbing there would let one declaration swallow the next, so the
//! climb only happens when the wrapper holds a single relevant child.
//!
//! One case has no name at all — `export default function () {}` — so
//! [`extract`] skips it. A chunker needs boundaries, not names, so those are
//! recognized here directly ([`anonymous_default_export`]).

use crate::symbols::extract;
use ast_grep_core::{AstGrep, Doc, Node};
use ast_grep_language::SupportLang;
use std::ops::Range;

/// One declaration's full source span and its cross-language kind (as
/// [`symbols`](crate::symbols) reports it: `function`, `class`, `struct`, …).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Declaration {
    /// Byte range into the parsed `text` — whole declaration, wrappers and
    /// leading trivia included.
    pub byte_range: Range<usize>,
    pub kind: &'static str,
    /// The declared name, or `None` for a boundary-only anonymous declaration
    /// (`export default function () {}`). The chunker ignores it; the review
    /// primitive (`changed_symbols`) reports it, `null` for the anonymous case.
    pub name: Option<String>,
}

/// Every declaration in `text`, in pre-order (an outer declaration precedes the
/// members nested inside it). Ranges may nest — a class range contains its
/// methods' — which is exactly what a chunker needs to build a cover; it does
/// **not** parse the file itself or touch the filesystem, so it carries no caps.
///
/// An unsupported language yields nothing; the caller falls back to line windows.
pub fn declarations(text: &str, lang: SupportLang) -> Vec<Declaration> {
    declarations_inner(text, lang, false)
}

/// The same list, but **without the two chunk-boundary omissions** — object-literal
/// property functions (`const api = { send: () => {} }`) and markdown setext
/// headings are declarations here, matching the symbol outline. The chunker drops
/// them because they are poor *boundaries* ([`is_object_property`],
/// [`is_flat_heading`]); the review primitive (`changed_symbols`) needs them,
/// because a diff can touch exactly those lines and a reviewer expects the symbol.
pub fn declarations_reviewed(text: &str, lang: SupportLang) -> Vec<Declaration> {
    declarations_inner(text, lang, true)
}

/// The review list, but abandoning the parse at `deadline` (`None` for no bound).
/// `None` return means the parse ran out of time — the caller must disclose the file
/// as unread, not report an empty or partial result over it. Guards a mislabeled
/// large payload (a 277 KB non-Rust file at a `.rs` path) from stalling the server,
/// the same way `find` bounds its structural parse.
pub fn declarations_reviewed_within(
    text: &str,
    lang: SupportLang,
    deadline: Option<std::time::Instant>,
) -> Option<Vec<Declaration>> {
    let ast = crate::parse::parse_within(text, lang, deadline)?;
    Some(declarations_from(&ast, text, lang, true))
}

fn declarations_inner(
    text: &str,
    lang: SupportLang,
    include_nonboundary: bool,
) -> Vec<Declaration> {
    declarations_from(&AstGrep::new(text, lang), text, lang, include_nonboundary)
}

fn declarations_from(
    ast: &AstGrep<ast_grep_core::tree_sitter::StrDoc<SupportLang>>,
    text: &str,
    lang: SupportLang,
    include_nonboundary: bool,
) -> Vec<Declaration> {
    let root = ast.root();
    let mut out = Vec::new();
    for node in root.dfs() {
        if !include_nonboundary && (is_object_property(&node) || is_flat_heading(&node)) {
            continue;
        }
        if let Some((name, kind)) = extract(&node, lang) {
            out.push(Declaration {
                byte_range: declaration_span(text, node, lang),
                kind,
                name: Some(name.text().to_string()),
            });
        } else if let Some(kind) = anonymous_default_export(&node, lang) {
            // The `export default …` statement is itself the outermost node, so
            // there is nothing to climb — only trivia to absorb.
            let mut byte_range = node.range();
            byte_range.start = leading_trivia_start(text, &node, byte_range.start);
            out.push(Declaration {
                byte_range,
                kind,
                name: None,
            });
        }
    }
    out
}

/// The one place the chunker deliberately sees *less* than the symbol outline.
///
/// An object-literal property holding a function (`const api = { send: () => {}
/// }`) is a real symbol — `find target=symbols` should list `send` — but it is
/// not a self-contained unit. Cutting there would emit `const api = {` as one
/// chunk, `send: () => {}` as another and `};` as a third, fragmenting a module
/// object that reads as a single thing and stripping `send` of the binding that
/// names it. Skipping it leaves the file to whatever encloses it, or to line
/// windows — the same chunks it got before object properties became symbols.
fn is_object_property<'r, D: Doc>(node: &Node<'r, D>) -> bool {
    node.kind().as_ref() == "pair"
}

/// The second place the chunker deliberately sees less than the symbol outline.
///
/// A markdown `setext_heading` is a real symbol — `find target=symbols` must
/// list every heading a document has, and the grammar does not nest setext, so
/// the outline matches those nodes directly. They are useless as *boundaries*
/// though: a `setext_heading` node spans only `Alpha\n-----\n`, not the body
/// beneath it, so cutting there would emit the underline as its own chunk and
/// leave the prose it titles to a separate gap. A setext document therefore
/// yields no declarations and falls back to line windows, exactly as it did
/// before markdown had a grammar.
fn is_flat_heading<'r, D: Doc>(node: &Node<'r, D>) -> bool {
    node.kind().as_ref() == "setext_heading"
}

/// Expand the matched (often inner) node to the whole declaration's byte range.
fn declaration_span<'r, D: Doc>(text: &str, node: Node<'r, D>, lang: SupportLang) -> Range<usize> {
    let mut node = node;
    // Climb language wrappers (decorators, export, const/let, Go's type block).
    // Guarded so a wrapper that holds several declarations is never absorbed.
    loop {
        let Some(parent) = node.parent() else { break };
        if is_wrapper(lang, &node, &parent) {
            node = parent;
        } else {
            break;
        }
    }
    let mut range = node.range();
    // Doc comments and Rust attributes precede the item as siblings, not
    // ancestors, so no climb reaches them — walk back over them instead.
    range.start = leading_trivia_start(text, &node, range.start);
    range
}

/// Whether `parent` is a language wrapper that should absorb `child`.
fn is_wrapper<'r, D: Doc>(lang: SupportLang, child: &Node<'r, D>, parent: &Node<'r, D>) -> bool {
    let pk = parent.kind();
    match lang {
        // `decorated_definition` wraps exactly one def/class via its `definition`
        // field, so it is always safe to absorb.
        SupportLang::Python => pk.as_ref() == "decorated_definition",
        SupportLang::TypeScript | SupportLang::Tsx | SupportLang::JavaScript => match pk.as_ref() {
            // An export statement wraps a single declaration.
            "export_statement" => true,
            // `const foo = () => {}`: the `variable_declarator` climbs to the
            // `const`/`let`/`var`.
            "lexical_declaration" | "variable_declaration" => is_sole_declarator(child, parent),
            _ => false,
        },
        // `type_spec` climbs to `type_declaration` for the `type` keyword, unless
        // the grouped `type ( A; B )` form holds several specs.
        SupportLang::Go => {
            pk.as_ref() == "type_declaration"
                && child.kind().as_ref() == "type_spec"
                && single_child_of_kind(parent, "type_spec")
        }
        // A C# event-field or field-lambda symbol is its `variable_declarator`,
        // two wrappers below the statement that carries the modifiers, type, and
        // attributes: declarator → `variable_declaration` → the declaration
        // statement. Climb both so the chunk reads `public event EventHandler
        // Changed;`, not just `Changed` — guarded like the JS `const a=..,b=..`
        // case, so `Func<int,int> A = .., B = ..;` never merges two lambdas.
        SupportLang::CSharp => match pk.as_ref() {
            "variable_declaration" => is_sole_declarator(child, parent),
            "event_field_declaration" | "field_declaration" | "local_declaration_statement" => {
                child.kind().as_ref() == "variable_declaration"
            }
            _ => false,
        },
        _ => false,
    }
}

/// Whether `child` is the *only* declarator its statement declares — the guard
/// that stops `const a = .., b = ..` (JS) or `Func<int,int> A = .., B = ..` (C#)
/// from letting one declaration's chunk swallow its sibling.
fn is_sole_declarator<'r, D: Doc>(child: &Node<'r, D>, parent: &Node<'r, D>) -> bool {
    child.kind().as_ref() == "variable_declarator"
        && single_child_of_kind(parent, "variable_declarator")
}

fn single_child_of_kind<'r, D: Doc>(node: &Node<'r, D>, kind: &str) -> bool {
    node.children()
        .filter(|c| c.kind().as_ref() == kind)
        .count()
        == 1
}

/// Extend a declaration's start back over the comments and attributes
/// immediately above it. These are preceding *siblings* in every grammar here —
/// tree-sitter treats comments as extras — so no parent climb reaches them.
///
/// The rule is **adjacency**, not comment syntax: a comment block touching the
/// declaration documents it in all eight languages (Rust `///`, JSDoc `/** */`,
/// Go's plain `//`, C# `///`, Python/Ruby `#`), while a blank line breaks the
/// association. Keying on the shared convention rather than on per-language doc
/// markers is what makes JSDoc land in the same chunk as its function — the text
/// a natural-language query is most likely to match.
fn leading_trivia_start<'r, D: Doc>(text: &str, node: &Node<'r, D>, mut start: usize) -> usize {
    let mut prev = node.prev();
    while let Some(sib) = prev {
        if !is_trivia(&sib) || !is_adjacent(text, sib.range().end, start) {
            break;
        }
        start = sib.range().start;
        prev = sib.prev();
    }
    start
}

/// Comment kinds across the linked grammars, plus Rust attribute items (`#[…]`),
/// which are siblings too. Other languages' annotations (`@Override`, `[Fact]`)
/// are children of the declaration, so they are already inside its range.
fn is_trivia<'r, D: Doc>(node: &Node<'r, D>) -> bool {
    matches!(
        node.kind().as_ref(),
        "comment"
            | "line_comment"
            | "block_comment"
            | "doc_comment"
            | "attribute_item"
            | "inner_attribute_item"
    )
}

/// Whether nothing but a single line break separates the two offsets — the
/// universal "this comment belongs to the thing below it" convention. A blank
/// line (two or more newlines) or any code between breaks the association.
fn is_adjacent(text: &str, from: usize, to: usize) -> bool {
    let Some(gap) = text.get(from..to) else {
        return false;
    };
    gap.chars().all(char::is_whitespace) && gap.matches('\n').count() <= 1
}

/// `export default function () {}`, `export default class {}`,
/// `export default () => {}` — anonymous, so [`extract`] (which needs a `name`
/// field for the symbol outline) skips them. A chunker needs only boundaries, so
/// claim them here; otherwise a file whose whole payload is one default export
/// falls back to blind line windows. Named default exports are left alone — they
/// already come through `extract`, with this statement as their wrapper.
fn anonymous_default_export<'r, D: Doc>(
    node: &Node<'r, D>,
    lang: SupportLang,
) -> Option<&'static str> {
    if !matches!(
        lang,
        SupportLang::TypeScript | SupportLang::Tsx | SupportLang::JavaScript
    ) || node.kind().as_ref() != "export_statement"
    {
        return None;
    }
    // Only the `default` form can omit a name.
    if !node.children().any(|c| c.kind().as_ref() == "default") {
        return None;
    }
    let inner = node
        .field("declaration")
        .or_else(|| node.field("value"))
        .filter(|i| i.field("name").is_none())?;
    match inner.kind().as_ref() {
        "function_declaration"
        | "generator_function_declaration"
        | "function_expression"
        | "function"
        | "generator_function"
        | "arrow_function" => Some("function"),
        "class_declaration" | "class" => Some("class"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {

    use super::*;

    /// Assert the span of the (single) declaration of `kind` includes `must` and
    /// starts no later than it — i.e. the wrapper/trivia was captured.
    fn assert_span_includes(text: &str, lang: SupportLang, kind: &str, must: &str) {
        let decls = declarations(text, lang);
        let d = decls
            .iter()
            .find(|d| d.kind == kind)
            .unwrap_or_else(|| panic!("no {kind} declaration in {decls:?}"));
        let span = &text[d.byte_range.clone()];
        assert!(
            span.contains(must),
            "the {kind} span should include {must:?}, got: {span:?}"
        );
    }

    #[test]
    fn python_span_includes_decorators() {
        let src = "@app.route('/x')\n@auth\ndef handler():\n    return 1\n";
        assert_span_includes(src, SupportLang::Python, "function", "@app.route");
        let cls = "@dataclass\nclass Point:\n    x: int\n";
        assert_span_includes(cls, SupportLang::Python, "class", "@dataclass");
    }

    #[test]
    fn typescript_span_includes_export_and_const() {
        assert_span_includes(
            "export function handle() {}\n",
            SupportLang::TypeScript,
            "function",
            "export",
        );
        // const-arrow: the `const` keyword must be inside the span.
        assert_span_includes(
            "const useThing = () => { return 1; };\n",
            SupportLang::TypeScript,
            "function",
            "const useThing",
        );
        // export + const: both.
        assert_span_includes(
            "export const build = () => 42;\n",
            SupportLang::TypeScript,
            "function",
            "export const build",
        );
        assert_span_includes(
            "export class Widget {}\n",
            SupportLang::TypeScript,
            "class",
            "export class Widget",
        );
    }

    #[test]
    fn go_span_includes_the_type_keyword() {
        assert_span_includes(
            "package p\ntype Widget struct {\n\tsize int\n}\n",
            SupportLang::Go,
            "struct",
            "type Widget struct",
        );
    }

    #[test]
    fn rust_span_includes_attributes_and_doc_comments() {
        let src =
            "/// A point in space.\n#[derive(Debug, Clone)]\npub struct Point {\n    x: i32,\n}\n";
        assert_span_includes(src, SupportLang::Rust, "struct", "/// A point in space.");
        assert_span_includes(src, SupportLang::Rust, "struct", "#[derive(Debug, Clone)]");
        // A plain comment two lines up is NOT pulled in.
        let plain = "// unrelated note\n\npub fn f() {}\n";
        let d = declarations(plain, SupportLang::Rust)
            .into_iter()
            .find(|d| d.kind == "function")
            .unwrap();
        assert!(
            !plain[d.byte_range].contains("unrelated"),
            "a non-doc comment is not part of the declaration"
        );
    }

    #[test]
    fn multi_declarator_const_does_not_swallow_its_sibling() {
        // Two arrow-fn consts in one statement: each stays its own declaration,
        // and neither range covers the other (climbing to the shared
        // lexical_declaration would merge them).
        let src = "const a = () => 1,\n      b = () => 2;\n";
        let decls = declarations(src, SupportLang::TypeScript);
        let fns: Vec<_> = decls.iter().filter(|d| d.kind == "function").collect();
        assert_eq!(
            fns.len(),
            2,
            "both arrow consts are declarations: {decls:?}"
        );
        assert!(
            !fns[0].byte_range.contains(&fns[1].byte_range.start),
            "the first declaration must not contain the second"
        );
    }

    #[test]
    fn nested_declarations_are_reported_and_contain_their_members() {
        // A class contains a method: pre-order yields the class first, and its
        // range contains the method's — what a chunker needs to build a cover.
        let src = "class Service {\n  handle() { return 1; }\n}\n";
        let decls = declarations(src, SupportLang::TypeScript);
        let class = decls.iter().find(|d| d.kind == "class").expect("class");
        let method = decls.iter().find(|d| d.kind == "method").expect("method");
        assert!(
            class.byte_range.start <= method.byte_range.start
                && method.byte_range.end <= class.byte_range.end,
            "the class range contains the method range: {decls:?}"
        );
    }

    #[test]
    fn doc_comments_attach_in_every_language_not_just_rust() {
        // JSDoc/TSDoc — the case a semantic query is most likely to match.
        assert_span_includes(
            "/** Handles billing. */\nexport function charge() {}\n",
            SupportLang::TypeScript,
            "function",
            "Handles billing",
        );
        // Go's doc convention is a plain `//` block directly above.
        assert_span_includes(
            "package p\n// Charge bills the customer.\nfunc Charge() {}\n",
            SupportLang::Go,
            "function",
            "Charge bills the customer",
        );
        // Python `#` comments above a def (its docstring is already inside).
        assert_span_includes(
            "# Charge the customer.\ndef charge():\n    pass\n",
            SupportLang::Python,
            "function",
            "Charge the customer",
        );
        // C# XML docs.
        assert_span_includes(
            "/// <summary>Bills the customer.</summary>\nclass Billing {}\n",
            SupportLang::CSharp,
            "class",
            "Bills the customer",
        );
        // Ruby.
        assert_span_includes(
            "# Bills the customer.\nclass Billing\nend\n",
            SupportLang::Ruby,
            "class",
            "Bills the customer",
        );
    }

    #[test]
    fn a_blank_line_breaks_the_comment_association() {
        // The adjacency rule: a comment separated by a blank line documents
        // nothing below it, so it stays out of the span (in every language).
        for (src, lang, kind) in [
            (
                "/** Unrelated. */\n\nexport function f() {}\n",
                SupportLang::TypeScript,
                "function",
            ),
            (
                "package p\n// Unrelated.\n\nfunc F() {}\n",
                SupportLang::Go,
                "function",
            ),
            (
                "// Unrelated.\n\npub fn f() {}\n",
                SupportLang::Rust,
                "function",
            ),
        ] {
            let d = declarations(src, lang)
                .into_iter()
                .find(|d| d.kind == kind)
                .unwrap_or_else(|| panic!("no {kind} in {src:?}"));
            assert!(
                !src[d.byte_range].contains("Unrelated"),
                "a comment above a blank line is not absorbed: {src:?}"
            );
        }
    }

    #[test]
    fn anonymous_default_exports_are_declarations() {
        // `extract` yields nothing for these (no name), but a chunker needs the
        // boundary — otherwise a file that is one default export line-windows.
        for src in [
            "export default function () {\n  return 1;\n}\n",
            "export default class {\n  m() {}\n}\n",
            "export default () => {\n  return 1;\n};\n",
        ] {
            let decls = declarations(src, SupportLang::TypeScript);
            assert!(
                decls.iter().any(|d| {
                    let s = &src[d.byte_range.clone()];
                    s.starts_with("export default")
                }),
                "the whole default export is one declaration: {src:?} → {decls:?}"
            );
        }
        // JSDoc rides along with it.
        assert_span_includes(
            "/** The app root. */\nexport default function () {}\n",
            SupportLang::TypeScript,
            "function",
            "The app root",
        );
    }

    #[test]
    fn javascript_arrow_consts_are_declarations_too() {
        // The symbol outline defers these for JS (B3.2), but a module written
        // entirely in this style must not fall back to blind line windows.
        assert_span_includes(
            "const handler = () => {\n  return 1;\n};\n",
            SupportLang::JavaScript,
            "function",
            "const handler",
        );
        assert_span_includes(
            "export const handler = function () {\n  return 1;\n};\n",
            SupportLang::JavaScript,
            "function",
            "export const handler",
        );
        // JSDoc rides along, same as everywhere else.
        assert_span_includes(
            "/** Handles the thing. */\nconst handler = () => 1;\n",
            SupportLang::JavaScript,
            "function",
            "Handles the thing",
        );
        // A plain data binding is still not a declaration.
        assert!(
            declarations("const LIMIT = 5;\n", SupportLang::JavaScript).is_empty(),
            "a value const is not a declaration"
        );
        // And the multi-declarator guard still holds for JS.
        let src = "const a = () => 1,\n      b = () => 2;\n";
        let fns: Vec<_> = declarations(src, SupportLang::JavaScript)
            .into_iter()
            .filter(|d| d.kind == "function")
            .collect();
        assert_eq!(fns.len(), 2, "both are declarations: {fns:?}");
        assert!(
            !fns[0].byte_range.contains(&fns[1].byte_range.start),
            "neither swallows the other"
        );
    }

    #[test]
    fn a_named_default_export_is_not_double_reported() {
        // `export default function App() {}` has a name, so `extract` already
        // reports it (with the export statement as its wrapper); the anonymous
        // path must not add a second, overlapping declaration.
        let src = "export default function App() {\n  return 1;\n}\n";
        let fns: Vec<_> = declarations(src, SupportLang::TypeScript)
            .into_iter()
            .filter(|d| d.kind == "function")
            .collect();
        assert_eq!(fns.len(), 1, "exactly one declaration: {fns:?}");
        assert!(
            src[fns[0].byte_range.clone()].starts_with("export default"),
            "and it still spans the export"
        );
    }

    #[test]
    fn a_file_with_no_declarations_yields_none() {
        // Module-level code with no def/class/etc. — empty, not a panic.
        // (Unlinked grammars never reach here: the server only calls
        // `declarations` after `grammar_for` returns one of the linked eight.)
        assert!(declarations("x = 1\nprint(x)\n", SupportLang::Python).is_empty());
    }

    #[test]
    fn every_range_slices_back_within_bounds() {
        // A sanity net: no expanded range ever runs past the source.
        let src = "package p\nfunc A() {}\ntype T struct{}\n";
        for d in declarations(src, SupportLang::Go) {
            assert!(d.byte_range.end <= src.len());
            assert!(
                src.get(d.byte_range.clone()).is_some(),
                "range on char boundary"
            );
        }
    }
}
