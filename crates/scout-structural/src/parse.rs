//! Parsing with a deadline, because one file can otherwise cost minutes.
//!
//! Tree-sitter is fast on source that parses: measured on this machine, 1.38 MB
//! of ordinary Rust builds a tree in 627 ms, and the cost is linear in the input.
//! What is *not* linear is **error recovery**, and a file only reaches a grammar
//! by its extension — `language_of` is a pure extension match — so a `.rs`
//! holding something that is not Rust is parsed as Rust and recovers from an
//! error on essentially every token:
//!
//! | input | valid Rust | content that is not Rust |
//! | --- | --- | --- |
//! | ~16 KB | 17 ms | 405 ms |
//! | ~67 KB | 58 ms | 6.4 s |
//! | ~277 KB | 352 ms | 85 s |
//! | ~1.38 MB | 627 ms | ~12 minutes (extrapolated) |
//!
//! The caps around this could not see it. `StructuralCaps::deadline` is checked
//! **between** files, and `parse_cap` counts files, so a single file blew the
//! whole budget with nothing to disclose: `find target=symbols` for a token that
//! happened to appear in such a file simply never returned.
//!
//! ## Why a deadline rather than a size cap
//!
//! Size does not separate the two columns above: the 1.38 MB file that parses in
//! 627 ms is fine, and the 277 KB file that takes 85 s is not. Any byte cap that
//! stops the second also throws away the first.
//!
//! ## Why tree-sitter's own timeout rather than a watchdog thread
//!
//! Because it actually stops. `ParseOptions::progress_callback` is invoked
//! during the parse and `ControlFlow::Break` abandons it, so `parse_with_options`
//! returns `None` and the thread is free. A watchdog could only *stop waiting* —
//! ast-grep exposes no cancellation, so the abandoned parse would keep a core
//! busy for its full duration, which is how scout got issue #272.
//!
//! ## Why the parser is built here rather than by ast-grep
//!
//! `AstGrep::new` constructs its own `tree_sitter::Parser` internally and offers
//! no hook for options. `StrDoc`'s fields and `Root::doc` are public, though, so
//! the tree can be produced here — with options — and handed over. That is the
//! whole reason `tree-sitter` is a direct dependency, pinned to the exact version
//! `ast-grep-core` resolves so both crates share one `Tree` type.

use ast_grep_core::AstGrep;
use ast_grep_core::tree_sitter::{LanguageExt, StrDoc};
use ast_grep_language::SupportLang;
use std::ops::ControlFlow;
use std::time::Instant;

/// Parse `text` as `lang`, abandoning the attempt at `deadline`.
///
/// `None` means the deadline passed mid-parse; the caller must treat that file
/// as unread and disclose it rather than report a complete result over a scope
/// it never finished. `None` for `deadline` parses without a bound, which is
/// what the tests of the extraction itself want.
pub fn parse_within(
    text: &str,
    lang: SupportLang,
    deadline: Option<Instant>,
) -> Option<AstGrep<StrDoc<SupportLang>>> {
    let Some(deadline) = deadline else {
        return Some(AstGrep::new(text, lang));
    };
    // Already out of time before the parse starts: report it as the same
    // abandonment rather than running one more unbounded parse.
    if Instant::now() >= deadline {
        return None;
    }

    let ts_lang = lang.get_ts_language();
    let mut parser = tree_sitter::Parser::new();
    parser.set_language(&ts_lang).ok()?;

    let bytes = text.as_bytes();
    let mut read = |offset: usize, _pos: tree_sitter::Point| -> &[u8] {
        bytes.get(offset..).unwrap_or_default()
    };
    // Bound to a named local: `ParseOptions::new()` is a temporary, and chaining
    // straight into `progress_callback` drops it while the callback still
    // borrows it.
    let mut callback = |_state: &tree_sitter::ParseState| {
        if Instant::now() >= deadline {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    };
    let options = tree_sitter::ParseOptions::new();
    let mut options = options.progress_callback(&mut callback);

    let tree = parser.parse_with_options(&mut read, None, Some(options.reborrow()))?;
    Some(AstGrep::doc(StrDoc {
        src: text.to_string(),
        lang,
        tree,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Content that is not the language its extension claims is what makes the
    /// parse superlinear, so it is what the deadline has to interrupt.
    fn unparseable(lines: usize) -> String {
        let mut s = String::with_capacity(lines * 16);
        for i in 0..lines {
            s.push_str(&format!("filler line {i}\n"));
        }
        s
    }

    #[test]
    fn a_parse_that_overruns_its_deadline_is_abandoned() {
        // 16k lines of non-Rust measured at ~85 s unbounded; a 300 ms deadline
        // must cut it, and must cut it *close* to 300 ms rather than at the end.
        let text = unparseable(16_000);
        let started = Instant::now();
        let out = parse_within(
            &text,
            SupportLang::Rust,
            Some(started + std::time::Duration::from_millis(300)),
        );
        let elapsed = started.elapsed();
        assert!(out.is_none(), "the overrun must be reported, not swallowed");
        assert!(
            elapsed < std::time::Duration::from_secs(20),
            "the parse must actually stop: took {elapsed:?} against a 300 ms \
             deadline, so the callback is not aborting it"
        );
    }

    /// The deadline must not cost a file that parses normally, which is every
    /// real source file — including large ones.
    #[test]
    fn ordinary_source_parses_well_inside_the_deadline() {
        let mut src = String::new();
        for i in 0..8_000 {
            src.push_str(&format!("pub fn f{i}() -> usize {{ {i} }}\n"));
        }
        let ast = parse_within(
            &src,
            SupportLang::Rust,
            Some(Instant::now() + std::time::Duration::from_secs(30)),
        )
        .expect("valid source parses");
        // The tree is usable, not a husk: the declarations are really there.
        let found = ast.root().dfs().count();
        assert!(found > 8_000, "expected a full tree, walked {found} nodes");
    }

    /// An absent deadline keeps the previous behaviour for callers that want it.
    #[test]
    fn no_deadline_parses_unbounded() {
        let ast = parse_within("fn main() {}", SupportLang::Rust, None).expect("parses");
        assert!(ast.root().dfs().count() > 1);
    }

    /// A deadline already in the past stops before parsing at all.
    #[test]
    fn an_expired_deadline_does_not_start_a_parse() {
        let past = Instant::now() - std::time::Duration::from_secs(1);
        assert!(parse_within("fn main() {}", SupportLang::Rust, Some(past)).is_none());
    }
}
