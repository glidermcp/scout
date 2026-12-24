//! Language token → tree-sitter grammar. The tokens are scout's own, produced
//! by `scout_lexical::language_of` (lowercase, LSP-ish); this maps the subset
//! we ship a grammar for. An unmapped token means the structural tier cannot
//! answer for that file, and the caller degrades honestly rather than guessing.

use ast_grep_language::SupportLang;

/// What one linked grammar can answer: which files it claims, and which symbol
/// kinds its outline actually produces.
pub struct GrammarCapability {
    /// The grammar name, as `server_status.tiers.structural.grammars` reports it.
    pub grammar: &'static str,
    /// File extensions this grammar parses, without the dot. Informational —
    /// routing goes through `scout_lexical::language_of` + [`grammar_for`], not
    /// through this list.
    pub extensions: &'static [&'static str],
    /// Every `symbol.kind` this grammar's arm of `symbols::extract` can emit,
    /// sorted. Coverage is deliberately uneven: `property`/`event` exist only in
    /// C#, `trait` only in Rust, because a kind is only listed where the language
    /// has the concept.
    pub kinds: &'static [&'static str],
}

/// The capability table — the **one** place languages and kinds are declared,
/// and the source every doc surface is checked against.
///
/// `kinds` is not documentation that can rot: `symbols.rs` runs a fixture per
/// grammar through the real outline and asserts the kinds produced are exactly
/// this set, so adding a kind without listing it here (or listing one that does
/// not work) fails the build.
const CAPABILITIES: &[GrammarCapability] = &[
    GrammarCapability {
        grammar: "rust",
        extensions: &["rs"],
        kinds: &[
            "enum", "function", "method", "module", "struct", "trait", "type",
        ],
    },
    GrammarCapability {
        // `.tsx` is served by the TSX dialect of this same grammar, so it is
        // covered here rather than listed as its own grammar.
        grammar: "typescript",
        extensions: &["ts", "mts", "cts", "tsx"],
        kinds: &[
            "class",
            "enum",
            "function",
            "interface",
            "method",
            "namespace",
            "type",
        ],
    },
    GrammarCapability {
        grammar: "csharp",
        extensions: &["cs"],
        kinds: &[
            "class",
            "enum",
            "event",
            "function",
            "interface",
            "method",
            "namespace",
            "property",
            "struct",
            "type",
        ],
    },
    GrammarCapability {
        // The JavaScript grammar parses JSX natively, so `.jsx` needs no dialect.
        grammar: "javascript",
        extensions: &["js", "mjs", "cjs", "jsx"],
        kinds: &["class", "function", "method"],
    },
    GrammarCapability {
        grammar: "python",
        extensions: &["py", "pyi"],
        kinds: &["class", "function", "method"],
    },
    GrammarCapability {
        grammar: "go",
        extensions: &["go"],
        kinds: &["function", "interface", "method", "struct"],
    },
    GrammarCapability {
        grammar: "java",
        extensions: &["java"],
        kinds: &["class", "enum", "interface", "method"],
    },
    GrammarCapability {
        grammar: "ruby",
        extensions: &["rb"],
        kinds: &["class", "function", "method", "module"],
    },
    GrammarCapability {
        // Prose, not code, and linked for the same reason the others are: a
        // document's headings are its declarations. Without a grammar a
        // markdown file falls back to blind 40-line windows, so a chunk holds
        // the tail of one topic and the head of the next, and its embedding is
        // the mean of both — measured on this repository as adr-006 failing to
        // rank for a near-verbatim quotation of its own sentence.
        grammar: "markdown",
        extensions: &["md", "markdown"],
        kinds: &["section"],
    },
];

pub fn capabilities() -> &'static [GrammarCapability] {
    CAPABILITIES
}

/// Grammar names reported by `server_status.tiers.structural.grammars`. Derived
/// from [`capabilities`] so the two can never disagree.
pub fn supported_grammars() -> Vec<&'static str> {
    CAPABILITIES.iter().map(|c| c.grammar).collect()
}

/// Map a scout language token onto the grammar that parses it. `None` = no
/// grammar in this build.
pub fn grammar_for(language_token: &str) -> Option<SupportLang> {
    match language_token {
        "rust" => Some(SupportLang::Rust),
        "typescript" => Some(SupportLang::TypeScript),
        // .tsx needs the TSX dialect: the plain TypeScript grammar rejects JSX.
        "typescriptreact" => Some(SupportLang::Tsx),
        "csharp" => Some(SupportLang::CSharp),
        // The JavaScript grammar parses JSX natively — one variant covers both
        // .js and .jsx (there is no Jsx dialect, unlike Tsx).
        "javascript" | "javascriptreact" => Some(SupportLang::JavaScript),
        "python" => Some(SupportLang::Python),
        "go" => Some(SupportLang::Go),
        "java" => Some(SupportLang::Java),
        "ruby" => Some(SupportLang::Ruby),
        "markdown" => Some(SupportLang::Markdown),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_shipped_tokens_and_rejects_the_rest() {
        assert_eq!(grammar_for("rust"), Some(SupportLang::Rust));
        assert_eq!(grammar_for("typescript"), Some(SupportLang::TypeScript));
        assert_eq!(
            grammar_for("typescriptreact"),
            Some(SupportLang::Tsx),
            ".tsx parses with the TSX dialect, not plain TypeScript"
        );
        assert_eq!(grammar_for("csharp"), Some(SupportLang::CSharp));
        // Both JS tokens share one variant — the grammar parses JSX natively.
        assert_eq!(grammar_for("javascript"), Some(SupportLang::JavaScript));
        assert_eq!(
            grammar_for("javascriptreact"),
            Some(SupportLang::JavaScript),
            ".jsx is native to the JavaScript grammar, not a separate dialect"
        );
        assert_eq!(grammar_for("python"), Some(SupportLang::Python));
        assert_eq!(grammar_for("go"), Some(SupportLang::Go));
        assert_eq!(grammar_for("java"), Some(SupportLang::Java));
        assert_eq!(grammar_for("ruby"), Some(SupportLang::Ruby));
        assert_eq!(
            grammar_for("markdown"),
            Some(SupportLang::Markdown),
            "prose is chunked at its headings, so it needs a grammar too"
        );

        // No grammar shipped for these — the caller must degrade, not guess.
        // `sql` and `svelte` are the two this repository most wants and cannot
        // have: ast-grep ships neither, so both need a hand-written Language
        // impl over a third-party crate rather than a feature flag.
        for token in ["sql", "svelte", "c", "cpp", "php", "swift"] {
            assert_eq!(grammar_for(token), None, "{token}");
        }
    }

    #[test]
    fn every_reported_grammar_is_mappable() {
        for grammar in supported_grammars() {
            assert!(
                grammar_for(grammar).is_some(),
                "server_status reports '{grammar}' but no token maps to it"
            );
        }
    }
}
