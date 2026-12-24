//! The persisted per-chunk payload and the id/version helpers for the semantic
//! vector store. Kept apart from the engine so the on-disk shape and the id
//! convention are testable in isolation.

use serde::{Deserialize, Serialize};

/// Per-chunk metadata persisted in the vector store (`FlatIndex<ChunkMeta>`).
///
/// Deliberately **no `language`**: `language_of` lives in the `scout-lexical`
/// tier, which a tier crate may not import (layering rule), so the server
/// derives language at the JSON boundary from `path`. The file's content hash
/// is **not** duplicated here either — it is the `FlatIndex` record's own
/// `hash`, shared by every chunk of the file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChunkMeta {
    /// Workspace-relative, forward-slash path of the source file.
    pub path: String,
    /// 1-based inclusive line range of the chunk (`Chunk::start_line/end_line`).
    pub start_line: usize,
    pub end_line: usize,
    /// A bounded, single-lined snippet, computed once at index time so the query
    /// path never re-reads disk. The server caps it further to `maxPreviewChars`.
    pub preview: String,
}

/// The delimiter joining a path to a chunk index in a record id. A
/// workspace-relative UTF-8 path never contains NUL, so the split back is
/// unambiguous and a file's chunks form the contiguous id family `{path}\0{0..n}`.
const ID_SEP: char = '\u{0}';

/// Stable id for the `idx`-th chunk of `path`.
pub fn chunk_id(path: &str, idx: usize) -> String {
    format!("{path}{ID_SEP}{idx}")
}

/// `(path, idx)` parsed back from a [`chunk_id`]; `None` for any id not in that
/// form (so a foreign store's records are skipped, not misattributed).
pub fn parse_chunk_id(id: &str) -> Option<(&str, u32)> {
    let (path, idx) = id.rsplit_once(ID_SEP)?;
    if path.is_empty() {
        return None;
    }
    Some((path, idx.parse().ok()?))
}

/// Longest stored preview, in bytes. The query response caps further to the
/// caller's `maxPreviewChars`; this only bounds what the store holds.
pub const MAX_STORED_PREVIEW: usize = 512;

/// A bounded, single-lined snippet of a chunk for the `preview` field: content
/// with runs of whitespace collapsed to single spaces, truncated on a UTF-8
/// char boundary at [`MAX_STORED_PREVIEW`] bytes.
pub fn snippet(text: &str) -> String {
    let mut out = String::new();
    for word in text.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
        if out.len() >= MAX_STORED_PREVIEW {
            break;
        }
    }
    if out.len() > MAX_STORED_PREVIEW {
        let mut end = MAX_STORED_PREVIEW;
        while end > 0 && !out.is_char_boundary(end) {
            end -= 1;
        }
        out.truncate(end);
    }
    out
}

/// The identity persisted with the index (`FlatIndex::new` version), so a change
/// to any of it invalidates the store on open: the embedding `model`+`dim` (the
/// vector space), the chunker `scheme` (the boundaries the vectors describe),
/// and `filter` — the configured admission rules, which decide *which files*
/// hold chunks at all. e.g. `"snowflake-arctic-embed-xs:384:decl-v5"`.
///
/// **An empty `filter` appends nothing.** Every store built before admission was
/// configurable, and every store built without configuring it, must keep exactly
/// the version they have — a trailing separator would discard all of them and
/// re-embed the world to record that nothing was set.
pub fn version_string(model_id: &str, dim: usize, scheme: &str, filter: &str) -> String {
    if filter.is_empty() {
        return format!("{model_id}:{dim}:{scheme}");
    }
    format!("{model_id}:{dim}:{scheme}:{filter}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunk_id_round_trips_including_dotted_paths() {
        for (path, idx) in [("src/api/handler.rs", 0u32), ("a.b.c/x.py", 42), ("f", 7)] {
            let id = chunk_id(path, idx as usize);
            assert_eq!(parse_chunk_id(&id), Some((path, idx)), "{id:?}");
        }
    }

    #[test]
    fn parse_chunk_id_rejects_non_ids() {
        assert_eq!(parse_chunk_id("src/main.rs"), None, "no separator");
        assert_eq!(parse_chunk_id("\u{0}3"), None, "empty path");
        assert_eq!(parse_chunk_id("p\u{0}x"), None, "non-numeric idx");
    }

    #[test]
    fn snippet_collapses_whitespace_and_caps_on_a_char_boundary() {
        let s = snippet("  fn  main() {\n    do_thing();\n}\n");
        assert_eq!(s, "fn main() { do_thing(); }", "one line, single spaces");

        // A long multibyte run must cap at <= MAX and never split a codepoint.
        let long = "é".repeat(1000); // 2 bytes each, no whitespace → one word
        let capped = snippet(&long);
        assert!(capped.len() <= MAX_STORED_PREVIEW);
        assert!(capped.chars().all(|c| c == 'é'), "no split codepoint");
    }

    #[test]
    fn version_string_is_model_dim_and_scheme() {
        assert_eq!(
            version_string("snowflake-arctic-embed-xs", 384, "decl", ""),
            "snowflake-arctic-embed-xs:384:decl"
        );
        // The scheme participates, so two chunkers over the same model differ.
        assert_ne!(
            version_string("m", 384, "line", ""),
            version_string("m", 384, "decl", "")
        );
    }

    #[test]
    fn an_unconfigured_filter_leaves_the_version_exactly_as_it_was() {
        // The property that decides whether adding configurable admission costs
        // every existing user a full re-embed. A trailing separator, or a hash
        // of two empty lists, would discard every store in the world to record
        // that nothing was configured.
        assert_eq!(
            version_string("m", 384, "decl-v5", ""),
            "m:384:decl-v5",
            "an empty filter appends nothing at all"
        );
        assert!(!version_string("m", 384, "decl-v5", "").ends_with(':'));
    }

    #[test]
    fn a_configured_filter_invalidates_the_store() {
        // The other half: configuring admission changes which files hold chunks,
        // which no content hash can see, so the version has to move.
        let plain = version_string("m", 384, "decl-v5", "");
        let filtered = version_string("m", 384, "decl-v5", "ab12cd34");
        assert_ne!(plain, filtered);
        assert_ne!(filtered, version_string("m", 384, "decl-v5", "ffffffff"));
    }
}
