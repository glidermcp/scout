//! Scout structural tier: tree-sitter backends behind the `find` surface —
//! backends, not new tools (scout-architecture.md, B3/B3.1). Two answers over
//! the same linked grammars: [`search`] runs ast-grep **patterns**
//! (`target=structural`), and [`symbols`] extracts a **declaration outline**
//! (`target=symbols`).
//!
//! Contract: neither ever errors (invariant 7). Whether this tier can answer is
//! a runtime fact — it depends on the scoped files' languages (and, for
//! `search`, on the pattern compiling for one of their grammars) — so the
//! caller settles it up front with `grammar_for` (+ `compiles` for patterns)
//! and degrades to the lexical tier (saying so via `meta.degraded`) when the
//! answer is no. That ordering matters: an unanswerable query must never reach
//! a backend and come back empty, which would read as "no such code exists".

mod changed;
mod decl;
mod engine;
mod language;
mod parse;
mod symbols;

pub use ast_grep_language::SupportLang;
pub use changed::{
    Covered, LineRange, addressable_ancestor_of, cover, declarations_of, declarations_of_within,
    line_spans, qualified_name, qualified_names, touched_indices,
};
pub use decl::{Declaration, declarations, declarations_reviewed};
pub use engine::{StructuralCaps, StructuralMatch, StructuralOutcome, compiles, search};
pub use language::{GrammarCapability, capabilities, grammar_for, supported_grammars};
pub use parse::parse_within;
pub use symbols::{SymbolMatch, SymbolOutcome, symbols};
