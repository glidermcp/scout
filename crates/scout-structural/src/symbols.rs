//! Syntactic symbol outline: declarations extracted by walking the parse tree,
//! not by resolving a project. This is the tree-sitter tier that answers
//! `find target=symbols` for the shipped grammars — kinds and containers come
//! straight from the *shape* of the source (a `function_item` inside an
//! `impl_item` is a method of that type), with no compiler, no type resolution,
//! and no cross-file linking. That semantic layer is the LSP tier (B6); this is
//! the universal, zero-setup baseline beneath it.
//!
//! Same discipline as [`crate::engine::search`]: parse-on-demand from disk (a
//! content edit does not bump `indexRevision`, so a cached tree would go
//! stale — see engine.rs), the shared file guards, and the cap/deadline/
//! `partial` scan contract. Results are deterministic
//! (document order) and carry no score — a declaration list is not ranked.

use crate::engine::{StructuralCaps, line_col, line_starts_of, preview_of};
use ast_grep_core::{Doc, Node};
use ast_grep_language::SupportLang;
// Shared with every tier that reads source, so "which files are text" and how a
// match previews stay identical across tiers (invariant 3).
use scout_core::scan::{
    ScanFingerprint, ScanRead, ScanStop, StopReason, file_fingerprint, read_scannable,
};
use std::path::Path;
use std::time::Instant;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolMatch {
    pub path: String,
    /// 1-based line/column of the symbol's **name**, char-based (jump target).
    pub line: u64,
    pub column: u64,
    pub end_line: u64,
    pub end_column: u64,
    /// The declared identifier.
    pub name: String,
    /// A cross-language kind: function/method/class/struct/enum/interface/
    /// trait/type/namespace/module/property/event.
    pub kind: &'static str,
    /// The nearest enclosing type/namespace, or `None` at the top level.
    pub container: Option<String>,
    /// The declaration's first line (its signature), ellipsized around the name.
    pub preview: String,
    /// Character-offset spans into `preview` (the name).
    pub spans: Vec<(usize, usize)>,
    /// The grammar node kind the symbol was read from, e.g. `function_item`.
    pub node_kind: String,
}

pub struct SymbolOutcome {
    pub fingerprint: ScanFingerprint,
    pub window: Vec<SymbolMatch>,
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

/// How often the node walk checks the deadline.
///
/// The walk has no natural bound. The match cap used to give it one, and a
/// request that pages deep raises that cap by its own `skip`, so the walk needs
/// a clock of its own. One large file would otherwise outlast
/// `limits.find-budget-ms` on its own. The lexical tier bounds its per-line
/// loop for the same reason.
const DEADLINE_CHECK_EVERY_NODES: usize = 512;

/// Extract the symbol outline of `files` (workspace-relative path paired with
/// the grammar that parses it — the caller resolves both, so tier crates stay
/// independent). `name_filter`, when present, keeps only symbols whose name
/// contains it (`case_insensitive` per smart-case); `None` yields the full
/// outline (the document-outline form B6's `get_symbols` will use). Order is
/// deterministic: files as given, symbols in document order.
pub fn symbols(
    root: &Path,
    files: &[(String, SupportLang)],
    name_filter: Option<&str>,
    case_insensitive: bool,
    skip: usize,
    take: usize,
    caps: &StructuralCaps,
) -> SymbolOutcome {
    let mut out = SymbolOutcome {
        fingerprint: ScanFingerprint::default(),
        window: Vec::new(),
        total: 0,
        partial: false,
        scanned_files: 0,
        stop: None,
    };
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

        // The name filter doubles as a sound prefilter: a symbol whose name
        // contains `token` means the file text contains it too (case-adjusted),
        // so a file that lacks it cannot contribute and need not be parsed. This
        // is what keeps a symbol lookup off huge unrelated files — the same
        // trick the pattern tier uses. The lowercase copy for the insensitive
        // case is far cheaper than parsing the file it lets us skip.
        if let Some(token) = name_filter {
            let present = if case_insensitive {
                text.to_lowercase().contains(&token.to_lowercase())
            } else {
                text.contains(token)
            };
            if !present {
                continue;
            }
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
        // The deadline reaches *inside* the parse, not just between files. Error
        // recovery is superlinear, so one file whose content is not the language
        // its extension claims can outlast the whole budget on its own — and it
        // used to, silently, because the check above had already passed when the
        // parse began.
        let Some(ast) = crate::parse_within(text.as_ref(), *lang, caps.deadline) else {
            out.partial = true;
            // Not counted in `scanned_files`: nothing was concluded about this
            // file, so the INCOMPLETE SCAN hint must not claim coverage of the
            // very file `stop` points at. Same convention as the deadline check
            // at the top of the loop, which breaks *before* the increment.
            out.scanned_files -= 1;
            out.stop = Some(ScanStop::new(rel, StopReason::Budget));
            break;
        };
        let root_node = ast.root();
        for (seen, node) in root_node.dfs().enumerate() {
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
            let Some((name_node, kind)) = extract(&node, *lang) else {
                continue;
            };
            let name = name_node.text();
            if let Some(token) = name_filter
                && !name_matches(&name, token, case_insensitive)
            {
                continue;
            }

            if out.total >= skip && out.window.len() < take {
                let range = name_node.range();
                let (line, column) = line_col(&text, &starts, range.start);
                let (end_line, end_column) = line_col(&text, &starts, range.end);
                let (preview, spans) = preview_of(
                    &text,
                    &starts,
                    range.start,
                    range.end,
                    caps.max_preview_chars,
                );
                out.window.push(SymbolMatch {
                    path: rel.clone(),
                    line,
                    column,
                    end_line,
                    end_column,
                    name: name.into_owned(),
                    kind,
                    container: container_of(&node, *lang),
                    preview,
                    spans,
                    node_kind: node.kind().into_owned(),
                });
            }
            out.total += 1;
        }

        // Re-check after the parse+walk: a single large file can overrun the
        // budget on its own, and only this check reports it (engine.rs keeps the
        // same guard — the completeness contract).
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

fn name_matches(name: &str, filter: &str, case_insensitive: bool) -> bool {
    if case_insensitive {
        name.to_lowercase().contains(&filter.to_lowercase())
    } else {
        name.contains(filter)
    }
}

/// Whether `decl`'s **nearest** enclosing scope (a type body or a function) is
/// one of `type_kinds` — i.e. it is a direct member, not a local nested inside a
/// function. Walking to the nearest scope rather than *any* ancestor is what
/// keeps a helper `def`/`fn` inside a method from being mislabeled a method of
/// the outer type.
fn is_member_of_type<D: Doc>(decl: &Node<'_, D>, type_kinds: &[&str], fn_kinds: &[&str]) -> bool {
    decl.ancestors()
        .find(|a| {
            let k = a.kind();
            type_kinds.contains(&k.as_ref()) || fn_kinds.contains(&k.as_ref())
        })
        .is_some_and(|a| type_kinds.contains(&a.kind().as_ref()))
}

/// A node kind that opens a function body. `container_of` stops at one: a
/// declaration nested inside a function is a local, not a member of whatever
/// type lexically encloses that function, so it has no type container.
fn is_function_scope(lang: SupportLang, kind: &str) -> bool {
    match lang {
        SupportLang::Rust => matches!(kind, "function_item"),
        SupportLang::Python => matches!(kind, "function_definition"),
        SupportLang::Ruby => matches!(kind, "method" | "singleton_method"),
        // Function *expressions* count too, or a local declared inside a class
        // field's body (`handler = () => { const helper = ... }`) would climb
        // past it and claim the class as its container. This list must stay a
        // superset of [`JS_FUNCTION_VALUE_KINDS`]: anything accepted there is a
        // body a binding can hold, so anything nested inside it is a local.
        SupportLang::JavaScript | SupportLang::TypeScript | SupportLang::Tsx => {
            matches!(
                kind,
                "function_declaration" | "generator_function_declaration" | "method_definition"
            ) || JS_FUNCTION_VALUE_KINDS.contains(&kind)
        }
        SupportLang::Go => matches!(kind, "function_declaration" | "method_declaration"),
        SupportLang::Java => matches!(kind, "method_declaration" | "constructor_declaration"),
        // Every callable member is a scope, plus the bodies a callable can
        // *hold*: accessor blocks (`get { … }`) and lambdas. Without these, a
        // local function inside a getter or a field-bound lambda would climb
        // past it and claim the class.
        SupportLang::CSharp => {
            CSHARP_CALLABLE_MEMBER_KINDS.contains(&kind)
                || CSHARP_LAMBDA_KINDS.contains(&kind)
                || kind == "accessor_declaration"
        }
        _ => false,
    }
}

/// The C# members that own a body, shared between [`extract`] (which makes each
/// one a symbol) and [`is_function_scope`] (which makes each one a scope wall).
/// One list on purpose: accepting a kind as a symbol without also treating it as
/// a scope produced false containers three separate times on the JS/TS slice.
/// Properties and events are here for the scope half — whatever kind they report
/// as, their accessor bodies hold locals, never members.
const CSHARP_CALLABLE_MEMBER_KINDS: [&str; 9] = [
    "method_declaration",
    "constructor_declaration",
    "local_function_statement",
    "operator_declaration",
    "conversion_operator_declaration",
    "destructor_declaration",
    "indexer_declaration",
    "property_declaration",
    "event_declaration",
];

/// The value forms a C# binding can hold — the analogue of
/// [`JS_FUNCTION_VALUE_KINDS`], and shared for the same reason.
const CSHARP_LAMBDA_KINDS: [&str; 2] = ["lambda_expression", "anonymous_method_expression"];

/// The function-shaped values a JS/TS binding can hold. Modern JS/TS declares
/// most functions by *binding an expression* rather than with the `function`
/// keyword, so the grammar node that carries the name is a binding
/// (`variable_declarator`, a class field, an object property) and the function
/// itself is only its value — which is why these need matching on the value, not
/// on the node kind alone.
const JS_FUNCTION_VALUE_KINDS: [&str; 4] = [
    "arrow_function",
    "function_expression",
    "function",
    "generator_function",
];

fn is_function_value<D: Doc>(node: &Node<'_, D>) -> bool {
    JS_FUNCTION_VALUE_KINDS.contains(&node.kind().as_ref())
}

/// A binding whose value is a function: `const f = () => {}`, a class field
/// `f = () => {}`, an object property `f: () => {}`. `name_field` differs per
/// construct (and per grammar — the JS class field names it `property` where TS
/// names it `name`), so the caller passes it.
///
/// Restricted to plain identifier names: a destructuring pattern
/// (`const {a, b} = ...`) or a computed/string key (`["on-" + x]: () => {}`)
/// declares no single identifier a jump target could land on.
/// The text of a markdown section's heading — `Alpha` from `## Alpha`.
///
/// **Only ATX headings nest**, which is why `kind` is a parameter of one value
/// today rather than a match over both. The grammar wraps each ATX heading and
/// its body in a `section` containing the sections of any deeper headings —
/// the containment a chunker's cover needs. It does not do this for setext: a
/// setext document is one flat `section` holding every heading as a sibling, so
/// those are matched directly instead (see the `Markdown` arm of `extract`).
///
/// Treating setext as a boundary by hand is the ambiguity that makes a
/// `#`-scanner unsafe: after a paragraph, `---` is equally a thematic break,
/// front matter, or a table rule.
fn heading_text<'r, D: Doc>(section: &Node<'r, D>, kind: &str) -> Option<Node<'r, D>> {
    let heading = section.children().find(|c| c.kind().as_ref() == kind)?;
    own_inline(&heading)
}

/// The `inline` text inside a heading node. It sits one or two levels down —
/// ATX puts it beside the level marker, setext inside a `paragraph` above the
/// underline — so this searches rather than assuming the shape.
fn own_inline<'r, D: Doc>(heading: &Node<'r, D>) -> Option<Node<'r, D>> {
    heading
        .clone()
        .dfs()
        .find(|n| n.kind().as_ref() == "inline")
}

fn function_binding<'r, D: Doc>(
    decl: &Node<'r, D>,
    name_field: &str,
    kind: &'static str,
) -> Option<(Node<'r, D>, &'static str)> {
    if !decl.field("value").is_some_and(|v| is_function_value(&v)) {
        return None;
    }
    decl.field(name_field)
        .filter(|n| {
            matches!(
                n.kind().as_ref(),
                "identifier" | "property_identifier" | "private_property_identifier"
            )
        })
        .map(|n| (n, kind))
}

/// If `decl` is a declaration this tier extracts, return its name node and the
/// cross-language kind. The kind is read from the grammar node kind, with one
/// piece of context: a Rust `function_item` is a `method` inside an `impl`/
/// `trait` and a free `function` otherwise. Everything else maps by kind alone.
pub(crate) fn extract<'r, D: Doc>(
    decl: &Node<'r, D>,
    lang: SupportLang,
) -> Option<(Node<'r, D>, &'static str)> {
    let kind = decl.kind();
    let named = |k: &'static str| decl.field("name").map(|n| (n, k));
    match lang {
        SupportLang::Rust => match kind.as_ref() {
            // A signature item is a bodyless declaration — a trait's required
            // method or an `extern` fn — and follows the same method-vs-function
            // rule as a full `function_item`.
            "function_item" | "function_signature_item" => {
                let is_method =
                    is_member_of_type(decl, &["impl_item", "trait_item"], &["function_item"]);
                decl.field("name")
                    .map(|n| (n, if is_method { "method" } else { "function" }))
            }
            "struct_item" => named("struct"),
            "enum_item" => named("enum"),
            "trait_item" => named("trait"),
            "type_item" => named("type"),
            "mod_item" => named("module"),
            _ => None,
        },
        SupportLang::TypeScript | SupportLang::Tsx => match kind.as_ref() {
            "function_declaration" | "generator_function_declaration" => named("function"),
            "class_declaration" | "abstract_class_declaration" => named("class"),
            "interface_declaration" => named("interface"),
            "enum_declaration" => named("enum"),
            "type_alias_declaration" => named("type"),
            "method_definition" | "method_signature" | "abstract_method_signature" => {
                named("method")
            }
            "internal_module" | "module" => named("namespace"),
            // `const foo = () => {}` / `const f = function () {}`: the declaration
            // node is a variable_declarator (const/let/var), not a
            // function_declaration. Extract the function-valued ones — arrow
            // functions, React components, hooks — as `function`, so an
            // identifier query that routes to `symbols` still finds them. A plain
            // data binding (`const N = 5`) or a destructuring pattern is not an
            // outline symbol and is skipped.
            "variable_declarator" => function_binding(decl, "name", "function"),
            // A class field holding an arrow (`handler = () => {}`) is a method in
            // every way that matters to a reader — the bound-`this` form React and
            // class-based TS lean on — but the grammar files it as a field.
            "public_field_definition" => function_binding(decl, "name", "method"),
            // An object-literal property holding a function (`send: () => {}`).
            // Its shorthand sibling `send() {}` is already a `method_definition`.
            "pair" => function_binding(decl, "key", "method"),
            _ => None,
        },
        SupportLang::CSharp => match kind.as_ref() {
            "class_declaration" => named("class"),
            "struct_declaration" => named("struct"),
            // One node kind covers both `record class` (the default) and
            // `record struct` (a value type); the `struct` keyword child is the
            // only signal the grammar gives to tell them apart.
            "record_declaration" => {
                let is_struct = decl.children().any(|c| c.kind().as_ref() == "struct");
                decl.field("name")
                    .map(|n| (n, if is_struct { "struct" } else { "class" }))
            }
            "interface_declaration" => named("interface"),
            "enum_declaration" => named("enum"),
            "namespace_declaration" | "file_scoped_namespace_declaration" => named("namespace"),
            "method_declaration" | "constructor_declaration" | "destructor_declaration" => {
                named("method")
            }
            // Half of a typical C# type is properties; `Area => w * h;` and the
            // accessor form are the same node kind.
            "property_declaration" => named("property"),
            // `event EventHandler Explicit { add {} remove {} }` — named directly.
            // (The field form is claimed at its declarator, below.)
            "event_declaration" => named("event"),
            // A named function type, like a TS type alias.
            "delegate_declaration" => named("type"),
            // `public int this[int i]` has no name field; the `this` keyword
            // child is its conventional name and jump target.
            "indexer_declaration" => decl
                .children()
                .find(|c| c.kind().as_ref() == "this")
                .map(|n| (n, "method")),
            // `operator +` names itself via the `operator` field (the `+` token);
            // a conversion operator (`implicit operator int`) is named by its
            // target type — exactly how C# itself identifies it.
            "operator_declaration" => decl.field("operator").map(|n| (n, "method")),
            "conversion_operator_declaration" => decl.field("type").map(|n| (n, "method")),
            "local_function_statement" => named("function"),
            // The name of a field, event-field, or local lives two levels down in
            // a `variable_declarator`; match there. An event declarator is always
            // a symbol; any other only when it binds a lambda — a data field
            // (`int A, B;`, `const Limit`) is not an outline symbol. Unlike JS,
            // the value is a bare child, not a `value` field.
            "variable_declarator" => {
                let binds_lambda = || {
                    decl.children()
                        .any(|c| CSHARP_LAMBDA_KINDS.contains(&c.kind().as_ref()))
                };
                match decl.parent().and_then(|p| p.parent())?.kind().as_ref() {
                    "event_field_declaration" => named("event"),
                    "field_declaration" if binds_lambda() => named("method"),
                    "local_declaration_statement" if binds_lambda() => named("function"),
                    _ => None,
                }
            }
            _ => None,
        },
        SupportLang::Python => match kind.as_ref() {
            // A `def` is a method inside a class body, a free function otherwise;
            // decorators wrap the def but the DFS reaches the inner node directly.
            "function_definition" => {
                let is_method =
                    is_member_of_type(decl, &["class_definition"], &["function_definition"]);
                decl.field("name")
                    .map(|n| (n, if is_method { "method" } else { "function" }))
            }
            "class_definition" => named("class"),
            _ => None,
        },
        SupportLang::JavaScript => match kind.as_ref() {
            // The TypeScript arm minus what JS has no syntax for (interface,
            // enum, namespace, signature-only members). The binding forms below
            // are *not* optional extras: modern JS declares most of its functions
            // that way, so a module written entirely in arrow-consts used to
            // produce an empty outline.
            "function_declaration" | "generator_function_declaration" => named("function"),
            "class_declaration" => named("class"),
            "method_definition" => named("method"),
            "variable_declarator" => function_binding(decl, "name", "function"),
            // The JS grammar names a class field's identifier `property`, where
            // the TypeScript grammar's `public_field_definition` names it `name`.
            "field_definition" => function_binding(decl, "property", "method"),
            "pair" => function_binding(decl, "key", "method"),
            _ => None,
        },
        SupportLang::Java => match kind.as_ref() {
            "class_declaration" | "record_declaration" => named("class"),
            // `@interface Foo {}` is an annotation type — interface-like.
            "interface_declaration" | "annotation_type_declaration" => named("interface"),
            "enum_declaration" => named("enum"),
            "method_declaration" | "constructor_declaration" => named("method"),
            _ => None,
        },
        SupportLang::Ruby => match kind.as_ref() {
            "class" => named("class"),
            "module" => named("module"),
            // A plain `def` is a method inside a class/module, a free function at
            // the top level. `singleton_class` (`class << self`) has no name → skip.
            "method" => {
                let is_method =
                    is_member_of_type(decl, &["class", "module"], &["method", "singleton_method"]);
                decl.field("name")
                    .map(|n| (n, if is_method { "method" } else { "function" }))
            }
            // `def obj.name` is always a method on its receiver — even at the top
            // level (Rails-style class methods). The receiver is its container.
            "singleton_method" => named("method"),
            _ => None,
        },
        SupportLang::Markdown => match kind.as_ref() {
            // The grammar already nests a section inside the section of the
            // heading above it, which is exactly the containment a chunker's
            // cover needs — no level arithmetic here.
            //
            // Keyed on the section's own ATX heading, which also drops the one
            // degenerate case for free: the grammar emits a heading-less
            // `section` for the newline between front matter and the first
            // heading, and a section with nothing to name is not a symbol.
            "section" => heading_text(decl, "atx_heading").map(|n| (n, "section")),
            // Setext headings are matched on their own rather than through the
            // section that holds them, because the grammar does not nest them:
            // a setext document is one flat `section` with every heading as a
            // sibling. Naming the section would report only the first and drop
            // the rest from the outline while coverage still claimed to be
            // complete. `declarations` excludes this kind from chunk
            // boundaries — see `is_flat_heading` there.
            "setext_heading" => own_inline(decl).map(|n| (n, "section")),
            _ => None,
        },
        SupportLang::Go => match kind.as_ref() {
            "function_declaration" => named("function"),
            "method_declaration" => named("method"),
            // An interface method element: `type R interface { Read() int }`.
            // Its container is the enclosing interface (handled in container_of).
            "method_elem" => named("method"),
            // Go nests type defs: `type_declaration` → `type_spec` (name, type).
            // The kind of the `type` child says struct vs interface; other
            // type_specs (aliases, named primitives) are not symbols we model.
            "type_spec" => match decl.field("type").map(|t| t.kind().into_owned()).as_deref() {
                Some("struct_type") => named("struct"),
                Some("interface_type") => named("interface"),
                _ => None,
            },
            _ => None,
        },
        _ => None,
    }
}

/// The name of the nearest enclosing type/namespace, walking ancestors. Rust
/// `impl` blocks name their subject via the `type` field (`impl Foo`), every
/// other container via `name`.
fn container_of<D: Doc>(decl: &Node<'_, D>, lang: SupportLang) -> Option<String> {
    // Go methods name their receiver type, which is a field of the method — not
    // an enclosing node — so the ancestor walk below would never find it.
    if matches!(lang, SupportLang::Go) && decl.kind().as_ref() == "method_declaration" {
        return go_receiver_type(decl);
    }
    // A Ruby singleton method (`def obj.name`) is a method on its receiver, also
    // a field of the def. `def self.x` is the exception: `self` means the
    // enclosing class/module, so fall through to the ancestor walk for it.
    if matches!(lang, SupportLang::Ruby)
        && decl.kind().as_ref() == "singleton_method"
        && let Some(obj) = decl.field("object")
        && obj.text().as_ref() != "self"
    {
        return Some(obj.text().into_owned());
    }
    // A markdown heading's container is the heading above it, which the grammar
    // already records by nesting each ATX section inside its parent's. Without
    // this the outline reports `container: null` for every heading and two
    // `## Usage` under different parents become indistinguishable.
    if matches!(lang, SupportLang::Markdown) {
        // Except for setext, which does not nest: a setext document is one flat
        // section holding every heading as a sibling, so the only ancestor
        // section is the one that also holds this heading's siblings. Naming it
        // would report a sibling as a parent, which is worse than saying
        // nothing.
        if decl.kind().as_ref() == "setext_heading" {
            return None;
        }
        return decl
            .ancestors()
            .find(|a| a.kind().as_ref() == "section")
            .and_then(|s| heading_text(&s, "atx_heading"))
            .map(|n| n.text().into_owned());
    }
    for anc in decl.ancestors() {
        let kind = anc.kind();
        // An intervening function scope means the decl is a local, not a member.
        if is_function_scope(lang, kind.as_ref()) {
            return None;
        }
        // An object literal has no name of its own — it is named by whatever
        // binds it (`const api = {...}` → `api`; `{ inner: {...} }` → `inner`),
        // which is what makes the module-object pattern readable in an outline.
        // An unbound literal (an inline argument) names nothing, so keep walking.
        if matches!(
            lang,
            SupportLang::JavaScript | SupportLang::TypeScript | SupportLang::Tsx
        ) && kind.as_ref() == "object"
        {
            if let Some(name) = object_binding_name(&anc) {
                return Some(name);
            }
            continue;
        }
        let name = match (lang, kind.as_ref()) {
            (SupportLang::Rust, "impl_item") => anc.field("type"),
            (SupportLang::Rust, "trait_item" | "mod_item") => anc.field("name"),
            (SupportLang::Python, "class_definition") => anc.field("name"),
            (SupportLang::JavaScript, "class_declaration") => anc.field("name"),
            (
                SupportLang::Java,
                "class_declaration"
                | "record_declaration"
                | "interface_declaration"
                | "annotation_type_declaration"
                | "enum_declaration",
            ) => anc.field("name"),
            (SupportLang::Ruby, "class" | "module") => anc.field("name"),
            // A Go interface method element's container is the enclosing
            // interface, named by its `type_spec`.
            (SupportLang::Go, "type_spec") => anc.field("name"),
            (
                SupportLang::TypeScript | SupportLang::Tsx,
                "class_declaration"
                | "abstract_class_declaration"
                | "interface_declaration"
                | "internal_module"
                | "module",
            ) => anc.field("name"),
            (
                SupportLang::CSharp,
                "class_declaration"
                | "record_declaration"
                | "struct_declaration"
                | "interface_declaration"
                | "namespace_declaration"
                | "file_scoped_namespace_declaration",
            ) => anc.field("name"),
            _ => None,
        };
        if let Some(n) = name {
            return Some(n.text().into_owned());
        }
    }
    None
}

/// The identifier an object literal is bound to, if any — every way a literal
/// acquires a name: a `const api = {…}` declarator, an `inner: {…}` property, or
/// a class field `api = {…}` (whose identifier the two grammars field
/// differently, `name` in TypeScript and `property` in JavaScript).
fn object_binding_name<D: Doc>(obj: &Node<'_, D>) -> Option<String> {
    let parent = obj.parent()?;
    let name = match parent.kind().as_ref() {
        "variable_declarator" | "public_field_definition" => parent.field("name"),
        "pair" => parent.field("key"),
        "field_definition" => parent.field("property"),
        _ => None,
    }?;
    // `#api = {…}` counts: a private field names its object exactly as a public
    // one does, and `function_binding` already accepts private names.
    matches!(
        name.kind().as_ref(),
        "identifier" | "property_identifier" | "private_property_identifier"
    )
    .then(|| name.text().into_owned())
}

/// The receiver type of a Go method: `func (t T) m()` / `func (t *T) m()` →
/// `T`. The name lives at `receiver` → `parameter_declaration` → `type`, with a
/// `pointer_type` wrapper to strip for pointer receivers.
fn go_receiver_type<D: Doc>(method: &Node<'_, D>) -> Option<String> {
    let receiver = method.field("receiver")?;
    let param = receiver
        .children()
        .find(|c| c.kind().as_ref() == "parameter_declaration")?;
    let ty = param.field("type")?;
    // Pointer receiver `(t *T)` wraps the type identifier; unwrap to the bare `T`.
    if ty.kind().as_ref() == "pointer_type"
        && let Some(id) = ty
            .children()
            .find(|c| c.kind().as_ref() == "type_identifier")
    {
        return Some(id.text().into_owned());
    }
    Some(ty.text().into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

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

    /// A file the scan abandoned is **not** part of the covered prefix.
    ///
    /// `scanned_files` and `stop` are read together — the INCOMPLETE SCAN hint
    /// says "scanned N of M, stopped at X" — so counting X as scanned has the
    /// disclosure claim coverage of the very file it points at. The deadline
    /// check at the top of the loop already breaks before the increment; the
    /// exits that abandon a file mid-way have to agree with it. The parse cap is
    /// the one such exit a test can pin exactly: it fires on a counter, not on a
    /// clock, so this stays deterministic on a loaded CI runner.
    #[test]
    fn an_abandoned_file_is_not_counted_as_scanned() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // Sorted order matters: the first file is parsed and concluded, which
        // exhausts a cap of one, so the second is abandoned at the cap check.
        // Both carry the search token so neither is prefiltered away — a
        // prefiltered file never reaches the cap check at all.
        write(
            root,
            "a_first.rs",
            "fn needle_here() {}
",
        );
        write(
            root,
            "b_second.rs",
            "fn needle_there() {}
",
        );

        let files = vec![
            ("a_first.rs".to_string(), SupportLang::Rust),
            ("b_second.rs".to_string(), SupportLang::Rust),
        ];
        let out = symbols(
            root,
            &files,
            Some("needle"),
            false,
            0,
            50,
            &StructuralCaps {
                parse_cap: 1,
                ..caps()
            },
        );

        assert!(out.partial, "the scan was cut short");
        assert_eq!(
            out.stop.as_ref().map(|s| s.reason),
            Some(StopReason::ParseCap),
            "the cap stopped it, not the budget: {:?}",
            out.stop
        );
        assert_eq!(
            out.stop.as_ref().map(|s| s.at.as_str()),
            Some("b_second.rs"),
            "the disclosure names where coverage ended"
        );
        assert_eq!(
            out.scanned_files, 1,
            "only the file the scan concluded counts; the abandoned one is where              coverage ended, not part of it"
        );
    }

    fn only(rel: &str, lang: SupportLang) -> Vec<(String, SupportLang)> {
        vec![(rel.to_string(), lang)]
    }

    /// Look a symbol up by name in a full-outline (no filter) result.
    fn find<'a>(out: &'a SymbolOutcome, name: &str) -> &'a SymbolMatch {
        out.window
            .iter()
            .find(|m| m.name == name)
            .unwrap_or_else(|| panic!("no symbol {name} in {:?}", names(out)))
    }
    #[test]
    fn every_markdown_heading_reaches_the_outline() {
        // Both heading forms, and the trap: the grammar nests a `section` per
        // ATX heading but gives a setext document one flat section holding
        // every heading as a sibling. Naming the section would report only the
        // first setext heading and silently drop the rest, while the response
        // still claimed complete coverage.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(
            root,
            "doc.md",
            "# Title\n\nIntro.\n\n\
             ## Alpha\n\nBody a.\n\n\
             ### Alpha one\n\nDeep.\n\n\
             Setext two\n----------\n\nBody b.\n\n\
             Setext three\n------------\n\nBody c.\n",
        );
        let out = symbols(
            root,
            &only("doc.md", SupportLang::Markdown),
            None,
            false,
            0,
            50,
            &caps(),
        );
        let found = names(&out);
        for heading in ["Title", "Alpha", "Alpha one", "Setext two", "Setext three"] {
            assert!(
                found.contains(&heading),
                "'{heading}' missing from the outline: {found:?}"
            );
        }
        assert!(
            out.window.iter().all(|m| m.kind == "section"),
            "every markdown symbol is a section: {:?}",
            out.window.iter().map(|m| m.kind).collect::<Vec<_>>()
        );

        // The hierarchy the grammar already records: a heading's container is
        // the heading above it, which is what tells two identically-named
        // subsections apart.
        assert_eq!(find(&out, "Title").container, None, "the top level");
        assert_eq!(find(&out, "Alpha").container.as_deref(), Some("Title"));
        assert_eq!(find(&out, "Alpha one").container.as_deref(), Some("Alpha"));
        // Setext does not nest, so naming its flat section would report a
        // sibling as a parent.
        assert_eq!(find(&out, "Setext two").container, None);
    }

    #[test]
    fn identical_markdown_subsection_names_are_told_apart_by_container() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(
            root,
            "guide.md",
            "# Install\n\n## Usage\n\nA.\n\n# Deploy\n\n## Usage\n\nB.\n",
        );
        let out = symbols(
            root,
            &only("guide.md", SupportLang::Markdown),
            Some("Usage"),
            false,
            0,
            50,
            &caps(),
        );
        let containers: Vec<Option<&str>> =
            out.window.iter().map(|m| m.container.as_deref()).collect();
        assert_eq!(
            containers,
            vec![Some("Install"), Some("Deploy")],
            "two 'Usage' headings are distinguished by the heading above them"
        );
    }

    fn names(out: &SymbolOutcome) -> Vec<&str> {
        out.window.iter().map(|m| m.name.as_str()).collect()
    }

    #[test]
    fn rust_kinds_and_container_and_method_vs_function() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(
            root,
            "src/lib.rs",
            "pub fn free() {}\n\
             pub struct Widget { size: u32 }\n\
             pub enum Color { Red }\n\
             pub trait Draw { fn draw(&self); }\n\
             impl Widget {\n    pub fn render(&self) {}\n}\n\
             pub mod util {\n    pub fn helper() {}\n}\n\
             extern \"C\" {\n    fn init();\n}\n\
             pub type Handle = u32;\n",
        );
        let out = symbols(
            root,
            &only("src/lib.rs", SupportLang::Rust),
            None,
            false,
            0,
            50,
            &caps(),
        );

        assert_eq!(find(&out, "free").kind, "function");
        assert_eq!(find(&out, "free").container, None);
        assert_eq!(find(&out, "Widget").kind, "struct");
        assert_eq!(find(&out, "Color").kind, "enum");
        assert_eq!(find(&out, "Draw").kind, "trait");
        // A trait's required method is a bodyless `function_signature_item`; it
        // still resolves as a method of the trait. An `extern` fn is a signature
        // item too, but a free function.
        assert_eq!(find(&out, "draw").kind, "method");
        assert_eq!(find(&out, "draw").container.as_deref(), Some("Draw"));
        assert_eq!(find(&out, "init").kind, "function");
        // A fn inside an impl is a method of that type; inside a mod it is still
        // a free function (only impl/trait make a method).
        let render = find(&out, "render");
        assert_eq!(render.kind, "method");
        assert_eq!(render.container.as_deref(), Some("Widget"));
        assert_eq!(find(&out, "util").kind, "module");
        assert_eq!(find(&out, "helper").kind, "function");
        assert_eq!(find(&out, "helper").container.as_deref(), Some("util"));
        // A type alias is a `type_item`, distinct from struct/enum.
        assert_eq!(find(&out, "Handle").kind, "type");
        // The location points at the name, not the `fn` keyword.
        assert_eq!(render.line, 6);
        assert_eq!(render.name, "render");
        assert!(!out.partial);
    }

    #[test]
    fn typescript_and_tsx_kinds_and_container() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(
            root,
            "app.ts",
            "export function handleRequest(r: Req) { return r; }\n\
             export class Api {\n  serve() {}\n}\n\
             export interface Shape { area(): number; }\n\
             export enum Dir { Up }\n\
             export type UserId = string;\n\
             namespace geo {\n  export class Point {}\n}\n\
             export abstract class Base {\n  abstract render(): void;\n}\n\
             export const useThing = () => {};\n\
             const makeThing = function () { return 1; };\n\
             const MAX = 5;\n",
        );
        let out = symbols(
            root,
            &only("app.ts", SupportLang::TypeScript),
            None,
            false,
            0,
            50,
            &caps(),
        );
        assert_eq!(find(&out, "handleRequest").kind, "function");
        assert_eq!(find(&out, "Api").kind, "class");
        assert_eq!(find(&out, "serve").kind, "method");
        assert_eq!(find(&out, "serve").container.as_deref(), Some("Api"));
        assert_eq!(find(&out, "Shape").kind, "interface");
        assert_eq!(find(&out, "Dir").kind, "enum");
        assert_eq!(find(&out, "UserId").kind, "type");
        assert_eq!(find(&out, "geo").kind, "namespace");
        assert_eq!(find(&out, "Point").container.as_deref(), Some("geo"));
        // An abstract member is an `abstract_method_signature`, distinct from a
        // normal method_signature — extracted all the same.
        assert_eq!(find(&out, "Base").kind, "class");
        assert_eq!(find(&out, "render").kind, "method");
        assert_eq!(find(&out, "render").container.as_deref(), Some("Base"));
        // A function-valued const/let is a `variable_declarator`, not a
        // `function_declaration` — an arrow function or a function expression
        // still extracts as `function`. A plain data binding does not.
        assert_eq!(find(&out, "useThing").kind, "function");
        assert_eq!(find(&out, "makeThing").kind, "function");
        assert!(
            !names(&out).contains(&"MAX"),
            "a non-function binding is not an outline symbol: {:?}",
            names(&out)
        );

        // The .tsx dialect parses JSX; a component function still extracts.
        write(
            root,
            "View.tsx",
            "export function View() {\n  return <div/>;\n}\n",
        );
        let tsx = symbols(
            root,
            &only("View.tsx", SupportLang::Tsx),
            None,
            false,
            0,
            50,
            &caps(),
        );
        assert_eq!(find(&tsx, "View").kind, "function");
    }

    #[test]
    fn csharp_kinds_and_nested_container() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(
            root,
            "Api.cs",
            "namespace Web {\n\
             \x20 public class Program {\n\
             \x20   public void Run() {}\n\
             \x20 }\n\
             \x20 public struct Point {}\n\
             \x20 public interface IShape {}\n\
             \x20 public enum Dir { Up }\n\
             \x20 public readonly record struct Money(decimal Amount);\n\
             \x20 public record Person(string Name);\n\
             }\n",
        );
        let out = symbols(
            root,
            &only("Api.cs", SupportLang::CSharp),
            None,
            false,
            0,
            50,
            &caps(),
        );
        assert_eq!(find(&out, "Web").kind, "namespace");
        assert_eq!(find(&out, "Program").kind, "class");
        assert_eq!(find(&out, "Program").container.as_deref(), Some("Web"));
        assert_eq!(find(&out, "Run").kind, "method");
        assert_eq!(find(&out, "Run").container.as_deref(), Some("Program"));
        assert_eq!(find(&out, "Point").kind, "struct");
        assert_eq!(find(&out, "IShape").kind, "interface");
        assert_eq!(find(&out, "Dir").kind, "enum");
        // A `record struct` is a value type (struct); a `record` (class) is a
        // class. Both are common in modern C# and both nest under the namespace.
        assert_eq!(find(&out, "Money").kind, "struct");
        assert_eq!(find(&out, "Money").container.as_deref(), Some("Web"));
        assert_eq!(find(&out, "Person").kind, "class");
    }

    #[test]
    fn csharp_members_beyond_methods_and_types() {
        // A C# API surface is mostly members the old arm could not see: half a
        // typical type is properties, and events/indexers/operators are part of
        // how a type is used. Each is pinned per node kind because the grammar
        // names them inconsistently (an indexer has no name field at all).
        let got = outline(
            "Widget.cs",
            SupportLang::CSharp,
            "namespace Web;\n\
             public class Widget\n{\n\
             \x20 public int Size { get; set; }\n\
             \x20 public int Area => Size * Size;\n\
             \x20 public event EventHandler Changed;\n\
             \x20 public event EventHandler Explicit { add { } remove { } }\n\
             \x20 public delegate void Handler(int x);\n\
             \x20 public int this[int i] => i;\n\
             \x20 public static Widget operator +(Widget a, Widget b) => a;\n\
             \x20 public static implicit operator int(Widget w) => w.Size;\n\
             \x20 ~Widget() { }\n\
             \x20 public Func<int, int> Double = x => x * 2;\n\
             \x20 private readonly Action _run = delegate { };\n\
             \x20 public int A, B;\n\
             \x20 private const int Limit = 5;\n\
             }\n",
        );
        for expected in [
            "Size:property@Widget",
            "Area:property@Widget",
            "Changed:event@Widget",
            "Explicit:event@Widget",
            "Handler:type@Widget",
            "this:method@Widget",
            "+:method@Widget",
            "int:method@Widget", // the conversion operator, named by its target
            "Widget:method@Widget", // the finalizer
            "Double:method@Widget",
            "_run:method@Widget",
        ] {
            assert!(
                got.contains(&expected.to_string()),
                "missing {expected}: {got:?}"
            );
        }
        // Data is not an outline symbol, however it is declared.
        for absent in ["A:", "B:", "Limit:"] {
            assert!(
                !got.iter().any(|s| s.starts_with(absent)),
                "a data field is not a symbol ({absent}): {got:?}"
            );
        }
    }

    #[test]
    fn a_csharp_local_function_is_not_a_member_of_its_type() {
        // Locals live inside a member's body — including inside a property
        // accessor or a field lambda, which the scope list has to cover or they
        // would climb out to the class.
        let got = outline(
            "Widget.cs",
            SupportLang::CSharp,
            "public class Widget\n{\n\
             \x20 public void Run()\n  {\n    int Local(int v) { return v; }\n    Local(1);\n  }\n\
             \x20 public int Size { get { int Inner() { return 1; } return Inner(); } }\n\
             }\n",
        );
        assert!(got.contains(&"Local:function".to_string()), "{got:?}");
        assert!(got.contains(&"Inner:function".to_string()), "{got:?}");
        assert!(
            !got.iter()
                .any(|s| s.starts_with("Local:function@") || s.starts_with("Inner:function@")),
            "a local is not a member of the enclosing type: {got:?}"
        );
        // The members that hold them are still members.
        assert!(got.contains(&"Run:method@Widget".to_string()), "{got:?}");
        assert!(got.contains(&"Size:property@Widget".to_string()), "{got:?}");
    }

    #[test]
    fn name_filter_is_substring_and_smart_case() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(
            root,
            "a.rs",
            "fn handle_request() {}\nfn handle_response() {}\nfn unrelated() {}\n",
        );
        let files = only("a.rs", SupportLang::Rust);

        // Substring: "handle" matches both handle_* but not unrelated.
        let out = symbols(root, &files, Some("handle"), false, 0, 50, &caps());
        let mut got = names(&out);
        got.sort_unstable();
        assert_eq!(got, vec!["handle_request", "handle_response"]);

        // Case-sensitive (smart-case sensitive) misses a differing case.
        assert_eq!(
            symbols(root, &files, Some("HANDLE"), false, 0, 50, &caps()).total,
            0
        );
        // Case-insensitive finds it.
        assert_eq!(
            symbols(root, &files, Some("HANDLE"), true, 0, 50, &caps()).total,
            2
        );
    }

    #[test]
    fn columns_are_character_based_at_the_name() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // A multi-byte prefix before the name: a byte column would over-count.
        write(root, "u.rs", "/* héllo ✨ */ fn tail() {}\n");
        let out = symbols(
            root,
            &only("u.rs", SupportLang::Rust),
            Some("tail"),
            false,
            0,
            50,
            &caps(),
        );
        assert_eq!(out.total, 1);
        let m = &out.window[0];
        assert_eq!(m.line, 1);
        // "/* héllo ✨ */ fn " is 17 chars, so the name starts at char column 18.
        assert_eq!(m.column, 18, "character column, not the larger byte offset");
        assert_eq!(m.name, "tail");
    }

    #[test]
    fn skips_unsupported_language_files_without_error() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "a.rs", "fn keep() {}\n");
        write(root, "b.py", "def drop(): pass\n");
        // A python file carrying a Rust grammar tag would just yield nothing;
        // here the caller only passes the rust file (grammar resolution is the
        // caller's job) — the point is a mixed list never errors.
        let out = symbols(
            root,
            &[("a.rs".to_string(), SupportLang::Rust)],
            None,
            false,
            0,
            50,
            &caps(),
        );
        assert_eq!(names(&out), vec!["keep"]);
    }

    #[test]
    fn a_deep_symbol_page_still_stops_at_the_deadline() {
        // The node walk lost its only bound when the cap became skip-relative,
        // so it carries its own clock now.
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

        let out = symbols(
            root,
            &files,
            None,
            false,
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
    fn python_functions_methods_and_classes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(
            root,
            "a.py",
            "def free():\n    pass\n\n\
             class Api:\n    def handle(self):\n        def helper():\n            pass\n\n\
             @decorator\ndef wrapped():\n    pass\n",
        );
        let out = symbols(
            root,
            &only("a.py", SupportLang::Python),
            None,
            false,
            0,
            50,
            &caps(),
        );
        assert_eq!(find(&out, "free").kind, "function");
        assert_eq!(find(&out, "free").container, None);
        assert_eq!(find(&out, "Api").kind, "class");
        let handle = find(&out, "handle");
        assert_eq!(handle.kind, "method");
        assert_eq!(handle.container.as_deref(), Some("Api"));
        // A decorated def is reached through the decorator wrapper by the DFS.
        assert_eq!(find(&out, "wrapped").kind, "function");
        // A def nested inside a method is a local function, not a class method:
        // its nearest scope is the method, so it is neither a method nor
        // contained by the class.
        let helper = find(&out, "helper");
        assert_eq!(helper.kind, "function");
        assert_eq!(helper.container, None);
    }

    #[test]
    fn javascript_and_jsx_functions_classes_methods() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(
            root,
            "a.js",
            "export function boot() {}\n\
             function* gen() {}\n\
             export class Api {\n  serve() {}\n}\n",
        );
        let out = symbols(
            root,
            &only("a.js", SupportLang::JavaScript),
            None,
            false,
            0,
            50,
            &caps(),
        );
        assert_eq!(find(&out, "boot").kind, "function");
        assert_eq!(find(&out, "gen").kind, "function", "generator function");
        assert_eq!(find(&out, "Api").kind, "class");
        assert_eq!(find(&out, "serve").kind, "method");
        assert_eq!(find(&out, "serve").container.as_deref(), Some("Api"));

        // .jsx uses the same JavaScript grammar — no separate dialect.
        write(
            root,
            "View.jsx",
            "export function View() {\n  return <div/>;\n}\n",
        );
        let jsx = symbols(
            root,
            &only("View.jsx", SupportLang::JavaScript),
            None,
            false,
            0,
            50,
            &caps(),
        );
        assert_eq!(find(&jsx, "View").kind, "function");
    }

    /// Full outline of one source string, as `name:kind[@container]` entries.
    fn outline(rel: &str, lang: SupportLang, src: &str) -> Vec<String> {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, rel, src);
        symbols(root, &only(rel, lang), None, false, 0, 200, &caps())
            .window
            .iter()
            .map(|m| match &m.container {
                Some(c) => format!("{}:{}@{c}", m.name, m.kind),
                None => format!("{}:{}", m.name, m.kind),
            })
            .collect()
    }

    /// A source file per grammar exercising **every** construct that grammar's
    /// arm of [`extract`] claims. Deliberately exhaustive: the test below asserts
    /// the kinds these produce are exactly what `capabilities()` documents, so a
    /// fixture that misses a construct fails rather than hiding a gap.
    fn capability_fixture(grammar: &str) -> (&'static str, &'static str) {
        match grammar {
            "rust" => (
                "a.rs",
                "fn free() {}\n\
                 struct S { x: i32 }\n\
                 enum E { A }\n\
                 trait T { fn required(&self); }\n\
                 type Alias = i32;\n\
                 mod m {}\n\
                 impl S { fn method(&self) {} }\n",
            ),
            "typescript" => (
                "a.ts",
                "function f() {}\n\
                 class C { m() {} }\n\
                 interface I { sig(): void; }\n\
                 enum E { A }\n\
                 type A = string;\n\
                 namespace N {}\n",
            ),
            "csharp" => (
                "A.cs",
                "namespace N;\n\
                 class C {\n\
                 \x20 public int P { get; set; }\n\
                 \x20 public event EventHandler Ev;\n\
                 \x20 public delegate void D(int x);\n\
                 \x20 public void M() { int Local() { return 1; } }\n\
                 }\n\
                 struct S {}\n\
                 interface I {}\n\
                 enum En { A }\n",
            ),
            "javascript" => ("a.js", "function f() {}\nclass C { m() {} }\n"),
            "python" => (
                "a.py",
                "def f():\n    pass\nclass C:\n    def m(self):\n        pass\n",
            ),
            "go" => (
                "a.go",
                "package p\n\
                 func F() {}\n\
                 type S struct { x int }\n\
                 type I interface { Read() int }\n\
                 func (s *S) M() {}\n",
            ),
            "java" => (
                "A.java",
                "class C { void m() {} }\ninterface I {}\nenum E { A }\n",
            ),
            "ruby" => (
                "a.rb",
                "def top\nend\nclass C\n  def m\n  end\nend\nmodule M\nend\n",
            ),
            // Both heading forms, a nested level, and a fenced block holding a
            // line that looks like a heading — the case a scanner gets wrong.
            "markdown" => (
                "a.md",
                "# Title\n\
                 \n\
                 Intro.\n\
                 \n\
                 ## Alpha\n\
                 \n\
                 ```sh\n\
                 # not a heading\n\
                 ```\n\
                 \n\
                 ### Alpha one\n\
                 \n\
                 Setext\n\
                 ------\n",
            ),
            other => panic!("no capability fixture for grammar '{other}'"),
        }
    }

    /// The contract behind every language table in the docs: what
    /// `capabilities()` claims each grammar emits is what it actually emits.
    ///
    /// Set equality both ways is the point. Adding a kind to an `extract` arm
    /// without documenting it fails here, and so does documenting a kind the
    /// parser never produces — the two failure modes a hand-maintained list
    /// cannot catch, and the reason the published tables can be trusted.
    #[test]
    fn documented_kinds_are_exactly_the_kinds_produced() {
        use std::collections::BTreeSet;

        for cap in crate::language::capabilities() {
            let lang = crate::language::grammar_for(cap.grammar)
                .unwrap_or_else(|| panic!("capabilities() lists unmappable '{}'", cap.grammar));
            let (rel, src) = capability_fixture(cap.grammar);
            let dir = tempfile::tempdir().unwrap();
            write(dir.path(), rel, src);
            let produced: BTreeSet<&str> =
                symbols(dir.path(), &only(rel, lang), None, false, 0, 500, &caps())
                    .window
                    .iter()
                    .map(|m| m.kind)
                    .collect();
            let documented: BTreeSet<&str> = cap.kinds.iter().copied().collect();
            assert_eq!(
                produced, documented,
                "{}: kinds produced by the outline differ from capabilities(); \
                 update the table (and the docs it backs) or the fixture",
                cap.grammar
            );
        }
    }

    #[test]
    fn capabilities_and_supported_grammars_agree() {
        let from_caps: Vec<&str> = crate::language::capabilities()
            .iter()
            .map(|c| c.grammar)
            .collect();
        assert_eq!(from_caps, crate::language::supported_grammars());
        // Extensions are what the docs promise; keep them non-empty and bare.
        for cap in crate::language::capabilities() {
            assert!(!cap.extensions.is_empty(), "{}", cap.grammar);
            for ext in cap.extensions {
                assert!(!ext.starts_with('.'), "{}: '{ext}' has a dot", cap.grammar);
            }
        }
    }

    #[test]
    fn function_valued_bindings_are_symbols_in_both_js_and_ts() {
        // Modern JS/TS binds most functions to a name rather than declaring them
        // with the `function` keyword. JavaScript used to skip every such form,
        // so an arrow-const module produced an empty outline.
        let src = "const handler = () => {};\n\
                   export const other = function () {};\n\
                   const gen = function* () {};\n\
                   const LIMIT = 5;\n\
                   const { a, b } = split();\n";
        for (rel, lang) in [
            ("a.js", SupportLang::JavaScript),
            ("a.ts", SupportLang::TypeScript),
        ] {
            let got = outline(rel, lang, src);
            assert!(
                got.contains(&"handler:function".to_string()),
                "{rel}: {got:?}"
            );
            assert!(
                got.contains(&"other:function".to_string()),
                "{rel}: {got:?}"
            );
            assert!(got.contains(&"gen:function".to_string()), "{rel}: {got:?}");
            // A data binding and a destructuring pattern are not outline symbols.
            assert!(
                !got.iter().any(|s| s.starts_with("LIMIT")),
                "{rel}: {got:?}"
            );
            assert!(!got.iter().any(|s| s.starts_with('a')), "{rel}: {got:?}");
        }
    }

    #[test]
    fn generator_declarations_are_symbols_in_typescript_too() {
        // The JavaScript arm had `generator_function_declaration` from B3.2 and
        // the TypeScript arm did not, so `function* x()` was invisible in .ts.
        let got = outline(
            "a.ts",
            SupportLang::TypeScript,
            "function* walk() {}\nexport function* stream() {}\n",
        );
        assert!(got.contains(&"walk:function".to_string()), "{got:?}");
        assert!(got.contains(&"stream:function".to_string()), "{got:?}");
    }

    #[test]
    fn class_fields_holding_arrows_are_methods_of_their_class() {
        // The bound-`this` form class components lean on. The two grammars name
        // the field's identifier differently (`name` vs `property`), which is the
        // kind of detail that makes this worth pinning per language.
        for (rel, lang) in [
            ("a.ts", SupportLang::TypeScript),
            ("a.js", SupportLang::JavaScript),
        ] {
            let got = outline(
                rel,
                lang,
                "class Widget {\n  handler = () => {};\n  size = 3;\n}\n",
            );
            assert!(
                got.contains(&"handler:method@Widget".to_string()),
                "{rel}: {got:?}"
            );
            assert!(
                !got.iter().any(|s| s.starts_with("size")),
                "a data field is not a symbol: {rel}: {got:?}"
            );
        }
    }

    #[test]
    fn object_literal_functions_are_methods_of_the_object() {
        // The module-object pattern: both the shorthand method and the arrow
        // property belong to `api`, which is what makes the outline readable.
        for (rel, lang) in [
            ("a.ts", SupportLang::TypeScript),
            ("a.js", SupportLang::JavaScript),
        ] {
            let got = outline(
                rel,
                lang,
                "const api = {\n  fetchIt() {},\n  send: () => {},\n  retries: 3,\n};\n",
            );
            assert!(
                got.contains(&"fetchIt:method@api".to_string()),
                "{rel}: {got:?}"
            );
            assert!(
                got.contains(&"send:method@api".to_string()),
                "{rel}: {got:?}"
            );
            assert!(
                !got.iter().any(|s| s.starts_with("retries")),
                "a data property is not a symbol: {rel}: {got:?}"
            );
        }
        // A nested literal is named by the property that holds it.
        let nested = outline(
            "a.ts",
            SupportLang::TypeScript,
            "const cfg = { inner: { run: () => {} } };\n",
        );
        assert!(
            nested.contains(&"run:method@inner".to_string()),
            "{nested:?}"
        );
    }

    #[test]
    fn every_function_value_kind_is_also_a_scope() {
        // The scope list and the accepted-value list must not drift: any body a
        // binding can hold is a body whose locals are locals. A generator
        // expression parses as `generator_function`, which the scope list once
        // missed, so `helper` was reported as a member of the class.
        for body in ["() => {}", "function () {}", "function* () {}"] {
            for (rel, lang) in [
                ("a.ts", SupportLang::TypeScript),
                ("a.js", SupportLang::JavaScript),
            ] {
                let src = body.replace("{}", "{ const helper = () => {}; }");
                let got = outline(rel, lang, &format!("class Widget {{\n  h = {src};\n}}\n"));
                assert!(
                    got.contains(&"helper:function".to_string()),
                    "{rel} {body}: local listed without a container: {got:?}"
                );
                assert!(
                    !got.contains(&"helper:function@Widget".to_string()),
                    "{rel} {body}: a local is not a member of the class: {got:?}"
                );
            }
        }
    }

    #[test]
    fn an_object_literal_in_a_class_field_names_its_members() {
        // The literal is bound by the field, not by a declarator or a pair, and
        // the two grammars field that identifier differently.
        for (rel, lang) in [
            ("a.ts", SupportLang::TypeScript),
            ("a.js", SupportLang::JavaScript),
        ] {
            let got = outline(
                rel,
                lang,
                "class Widget {\n  api = { send: () => {} };\n}\n",
            );
            assert!(
                got.contains(&"send:method@api".to_string()),
                "{rel}: named by the field's object, not the class: {got:?}"
            );
            // A private field names its object exactly as a public one does.
            let private = outline(
                rel,
                lang,
                "class Widget {\n  #api = { send: () => {} };\n}\n",
            );
            assert!(
                private.contains(&"send:method@#api".to_string()),
                "{rel}: a private field still names its object: {private:?}"
            );
        }
    }

    #[test]
    fn a_local_inside_a_class_field_arrow_is_not_a_member() {
        // Without treating arrow/function expressions as function scopes, this
        // local would climb past the field and claim `Widget` as its container.
        let got = outline(
            "a.ts",
            SupportLang::TypeScript,
            "class Widget {\n  handler = () => {\n    const helper = () => {};\n    return helper;\n  };\n}\n",
        );
        assert!(
            got.contains(&"helper:function".to_string()),
            "the local is still listed, without a container: {got:?}"
        );
        assert!(
            !got.contains(&"helper:function@Widget".to_string()),
            "but it is not a member of the class: {got:?}"
        );
    }

    #[test]
    fn java_types_and_members() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(
            root,
            "A.java",
            "class Program {\n  void run() {}\n}\n\
             interface Shape { int area(); }\n\
             enum Dir { UP }\n\
             record Point(int x, int y) {}\n\
             @interface Marker {}\n",
        );
        let out = symbols(
            root,
            &only("A.java", SupportLang::Java),
            None,
            false,
            0,
            50,
            &caps(),
        );
        assert_eq!(find(&out, "Program").kind, "class");
        assert_eq!(find(&out, "run").kind, "method");
        assert_eq!(find(&out, "run").container.as_deref(), Some("Program"));
        assert_eq!(find(&out, "Shape").kind, "interface");
        assert_eq!(
            find(&out, "area").kind,
            "method",
            "an interface method is still a method"
        );
        assert_eq!(find(&out, "area").container.as_deref(), Some("Shape"));
        assert_eq!(find(&out, "Dir").kind, "enum");
        assert_eq!(find(&out, "Point").kind, "class", "a record is class-like");
        // An @interface annotation type is interface-like.
        assert_eq!(find(&out, "Marker").kind, "interface");
    }

    #[test]
    fn ruby_classes_modules_and_methods() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(
            root,
            "a.rb",
            "def free\nend\n\
             module Geo\n  class Point\n    def dist\n    end\n    def self.origin\n    end\n  end\nend\n\
             def User.lookup\nend\n",
        );
        let out = symbols(
            root,
            &only("a.rb", SupportLang::Ruby),
            None,
            false,
            0,
            50,
            &caps(),
        );
        // A top-level def is a free function; a def inside a class/module is a method.
        assert_eq!(find(&out, "free").kind, "function");
        assert_eq!(find(&out, "Geo").kind, "module");
        assert_eq!(find(&out, "Point").kind, "class");
        assert_eq!(find(&out, "Point").container.as_deref(), Some("Geo"));
        let dist = find(&out, "dist");
        assert_eq!(dist.kind, "method");
        assert_eq!(dist.container.as_deref(), Some("Point"));
        // `def self.origin` in a class → a method whose container is that class.
        let origin = find(&out, "origin");
        assert_eq!(origin.kind, "method", "singleton method (def self.x)");
        assert_eq!(origin.container.as_deref(), Some("Point"));
        // A top-level `def User.lookup` is a class method on User — a method even
        // with no enclosing class/module, with the receiver as its container.
        let lookup = find(&out, "lookup");
        assert_eq!(lookup.kind, "method");
        assert_eq!(lookup.container.as_deref(), Some("User"));
    }

    #[test]
    fn go_functions_methods_structs_and_receiver_container() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(
            root,
            "a.go",
            "package main\n\
             func Free() {}\n\
             type Widget struct { size int }\n\
             type Shape interface { Area() int }\n\
             func (w Widget) Render() {}\n\
             func (w *Widget) Resize() {}\n",
        );
        let out = symbols(
            root,
            &only("a.go", SupportLang::Go),
            None,
            false,
            0,
            50,
            &caps(),
        );
        assert_eq!(find(&out, "Free").kind, "function");
        assert_eq!(find(&out, "Widget").kind, "struct");
        assert_eq!(find(&out, "Shape").kind, "interface");
        // An interface method element is a method contained by the interface.
        let area = find(&out, "Area");
        assert_eq!(area.kind, "method");
        assert_eq!(area.container.as_deref(), Some("Shape"));
        // The method's container is its receiver type — a field of the method,
        // not an enclosing node. Value and pointer receiver both resolve to Widget.
        let render = find(&out, "Render");
        assert_eq!(render.kind, "method");
        assert_eq!(render.container.as_deref(), Some("Widget"));
        let resize = find(&out, "Resize");
        assert_eq!(resize.kind, "method");
        assert_eq!(
            resize.container.as_deref(),
            Some("Widget"),
            "a pointer receiver (*Widget) unwraps to the bare type"
        );
    }
}
