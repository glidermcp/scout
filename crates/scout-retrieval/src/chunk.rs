//! Chunking: how a file is split into the units the embedder sees.
//!
//! This crate ships the language-agnostic **line-window** chunker (the fallback
//! used wherever no tree-sitter grammar covers a file) and the [`Chunker`] seam
//! it plugs into. The structural (declaration-boundary) chunker is composed at
//! the **server** layer, not here: it needs `scout-structural`, and this shared
//! lower layer may not depend on a tier crate. It reuses the primitives below —
//! [`indexable_text`], [`snap_to_lines`], [`chunk_span`] — to turn declaration
//! byte ranges into `Chunk`s.

use scout_core::scan::{MAX_SCAN_FILE_BYTES, looks_binary};
use std::ops::Range;

/// A chunk's byte span is capped here regardless of line count. One very long
/// line (minified JS, a one-line log) under the file-size cap would otherwise
/// become a multi-MB chunk that the embedder must copy and tokenize before
/// truncating to ~512 tokens — a memory/time blow-up. 8 KiB comfortably exceeds
/// that token budget. Public so the structural chunker applies the same ceiling.
pub const MAX_CHUNK_BYTES: usize = 8 * 1024;

/// Turns a file's raw bytes into embeddable chunks, or `None` when the file must
/// not be indexed at all (binary, oversized, not valid UTF-8).
///
/// The seam that lets the server inject a grammar-aware chunker without this
/// crate depending on `scout-structural` (mirrors how `Embedder` is injected).
pub trait Chunker: Send + Sync {
    fn chunk(&self, path: &str, bytes: &[u8]) -> Option<Vec<Chunk>>;
    /// Identifies the chunking scheme in the persisted store's version, so a
    /// change of scheme invalidates the store and forces a re-embed (content
    /// hashes alone cannot see a boundary change).
    fn scheme(&self) -> &'static str;

    /// Whether this chunker emits chunks for `path`, decided from the name
    /// alone — and therefore **before the file is read**.
    ///
    /// A chunker that rejects a whole class of files by name (lockfiles,
    /// vendored trees, generated sources) makes that decision inside `chunk`,
    /// which needs the bytes. The caller must therefore read and hash a file it
    /// was always going to discard, on every reconcile and every process start.
    /// This is the same decision, asked early enough to skip the read — and it
    /// also lets a scheduler cost the path at zero without lying.
    ///
    /// **`admits(p) == false` must imply `chunk(p, _) == None`**, or a file
    /// would silently leave the index. The converse does not hold: an admitted
    /// path still yields nothing when its *content* is binary, oversized, or
    /// not UTF-8, which no name can predict.
    ///
    /// Default: yes. Only a chunker with a name-based rule overrides it.
    fn admits(&self, _path: &str) -> bool {
        true
    }

    /// Identifies the *configured* part of [`Self::admits`], for the persisted
    /// store's version.
    ///
    /// [`Self::scheme`] pins the boundaries a build of scout can produce, and
    /// it is `&'static str` because those are fixed at compile time. Admission
    /// is not: a repository can withdraw or re-admit paths through config, and
    /// changing that changes which files hold chunks — a boundary change in the
    /// same sense, invisible to every content hash.
    ///
    /// **Empty means "nothing configured", and must stay byte-for-byte empty in
    /// that case**, because the store version is built from it. A value that
    /// merely *looked* constant — a hash of two empty lists, say — would change
    /// the version for every existing user and re-embed the world for nothing.
    fn filter_id(&self) -> String {
        String::new()
    }

    /// A per-path discriminator that, together with a file's content hash, fully
    /// determines this chunker's output for that file: two paths that share bytes
    /// **and** this value chunk identically. The embedding cache keys entries on
    /// `(content hash, this)`, so it never serves vectors chunked under a
    /// different shape — most importantly the same bytes seen under `.rs`
    /// (declaration chunks) versus `.txt` (line windows), which `scheme()` and
    /// the content hash alone cannot tell apart.
    ///
    /// Default empty: a chunker whose boundaries depend only on the bytes (line
    /// windows) needs no discriminator, and empty must stay byte-for-byte empty
    /// so those files share one cache entry regardless of extension.
    fn output_key(&self, _path: &str) -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("")
    }

    /// The chunker's *runtime* output-shaping configuration, for the embedding
    /// cache namespace. [`Self::scheme`] pins the compile-time boundary logic, and
    /// [`Self::output_key`] the per-path language, but the window size and overlap
    /// are set from config and also move the boundaries (the gaps between
    /// declarations, oversized-declaration leaves, and the whole-file fallback all
    /// line-window at these values). Two roots with different `chunk-size` /
    /// `chunk-overlap` therefore chunk the same bytes differently, and the cache
    /// must not share vectors between them — so this rides in the namespace beside
    /// the scheme. Empty default: a chunker with no window has nothing to add.
    fn chunk_window_id(&self) -> String {
        String::new()
    }
}

/// The always-available fallback: fixed line windows, ignoring `path`.
pub struct LineWindowChunker {
    size: usize,
    overlap: usize,
}

impl LineWindowChunker {
    pub fn new(size: usize, overlap: usize) -> Self {
        LineWindowChunker { size, overlap }
    }
}

impl Chunker for LineWindowChunker {
    fn chunk(&self, _path: &str, bytes: &[u8]) -> Option<Vec<Chunk>> {
        chunk_file(bytes, self.size, self.overlap)
    }
    fn scheme(&self) -> &'static str {
        "line"
    }
    fn chunk_window_id(&self) -> String {
        format!("s{}o{}", self.size, self.overlap)
    }
}

/// The indexability gate, shared by every chunker: the UTF-8 text of a file, or
/// `None` when it is binary, over the scan cap, or not valid UTF-8. Strict UTF-8
/// is load-bearing — a lossy decode would insert replacement chars and shift
/// every `Chunk.byte_range` off the real file bytes.
pub fn indexable_text(bytes: &[u8]) -> Option<&str> {
    if bytes.len() as u64 > MAX_SCAN_FILE_BYTES || looks_binary(bytes) {
        return None;
    }
    std::str::from_utf8(bytes).ok()
}

/// Byte offset of the start of each line (`[0, ..]`), so line math is computed
/// once per file and shared across a structural cover's many segments.
pub fn line_starts_of(text: &str) -> Vec<usize> {
    let mut v = vec![0usize];
    v.extend(text.match_indices('\n').map(|(i, _)| i + 1));
    v
}

/// 1-based line number of `byte`.
fn line_number(line_starts: &[usize], byte: usize) -> usize {
    line_starts.partition_point(|&s| s <= byte)
}

/// Expand `range` to the whole lines it touches: from the start of the line
/// holding `range.start` to the start of the line after the one holding its last
/// byte (or end of text). An empty range stays empty.
pub fn snap_to_lines(text: &str, line_starts: &[usize], range: Range<usize>) -> Range<usize> {
    if range.start >= range.end {
        return range.start..range.start;
    }
    let start = line_starts[line_number(line_starts, range.start) - 1];
    let last_line = line_number(line_starts, range.end - 1);
    let end = line_starts.get(last_line).copied().unwrap_or(text.len());
    start..end
}

/// Chunk one byte sub-range of `text` into whole-line chunks: a single chunk when
/// the (line-snapped) range fits [`MAX_CHUNK_BYTES`], else line windows of
/// `size`/`overlap`. The structural chunker calls this for each declaration and
/// for the gaps between them; `line_starts` is precomputed by the caller.
pub fn chunk_span(
    text: &str,
    line_starts: &[usize],
    range: Range<usize>,
    size: usize,
    overlap: usize,
) -> Vec<Chunk> {
    let range = snap_to_lines(text, line_starts, range);
    if range.is_empty() {
        return Vec::new();
    }
    if range.len() <= MAX_CHUNK_BYTES {
        return vec![Chunk {
            start_line: line_number(line_starts, range.start),
            end_line: line_number(line_starts, range.end - 1),
            text: text[range.clone()].to_string(),
            byte_range: range,
        }];
    }
    // Oversized: reuse the line-window path over the substring, then shift the
    // byte offsets and line numbers back onto the whole file. `range` starts at a
    // line boundary, so `line_window`'s 1-based numbering maps by a fixed offset.
    let base_line = line_number(line_starts, range.start) - 1;
    line_window(&text[range.clone()], size, overlap)
        .into_iter()
        .map(|c| Chunk {
            byte_range: (c.byte_range.start + range.start)..(c.byte_range.end + range.start),
            start_line: c.start_line + base_line,
            end_line: c.end_line + base_line,
            text: c.text,
        })
        .collect()
}

/// A slice of a source file to embed as one unit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chunk {
    /// Byte range into the original text; always whole lines.
    pub byte_range: Range<usize>,
    /// 1-based inclusive line range.
    pub start_line: usize,
    pub end_line: usize,
    /// The chunk's own text (`text[byte_range]`).
    pub text: String,
}

/// Split `text` into overlapping windows of `size` lines, stepping by
/// `size - overlap` lines. `overlap` is clamped below `size` so windows always
/// make forward progress. Short input yields a single chunk; empty input none.
///
/// Ranges are whole-line: `byte_range` spans from the start of the first line to
/// the end of the last (including its newline), so a caller can slice the source
/// or report line numbers directly.
pub fn line_window(text: &str, size: usize, overlap: usize) -> Vec<Chunk> {
    if text.is_empty() {
        return Vec::new();
    }
    let size = size.max(1);
    let overlap = overlap.min(size - 1);
    let step = size - overlap;

    // Byte offset of the start of each line. A trailing newline produces a final
    // entry equal to `text.len()` (an empty phantom line) — excluded from the
    // content-line count so the last window doesn't over-report a blank line.
    let mut line_starts = vec![0usize];
    line_starts.extend(text.match_indices('\n').map(|(i, _)| i + 1));
    let content_lines = if text.ends_with('\n') {
        line_starts.len() - 1
    } else {
        line_starts.len()
    };

    let mut chunks = Vec::new();
    let mut w = 0usize;
    while w < content_lines {
        let end = (w + size).min(content_lines); // exclusive, 0-based
        let byte_start = line_starts[w];
        let line_end = line_starts.get(end).copied().unwrap_or(text.len());
        // Cap the byte span (see MAX_CHUNK_BYTES). On a clamp, recompute the last
        // line the chunk actually reaches so start/end lines stay truthful.
        let (byte_end, end_line) = if line_end - byte_start > MAX_CHUNK_BYTES {
            let capped = floor_char_boundary(text, byte_start + MAX_CHUNK_BYTES);
            let line = line_starts
                .partition_point(|&s| s <= capped.saturating_sub(1))
                .max(w + 1);
            (capped, line)
        } else {
            (line_end, end) // last included line (0-based end-1) is `end` 1-based
        };
        chunks.push(Chunk {
            byte_range: byte_start..byte_end,
            start_line: w + 1,
            end_line,
            text: text[byte_start..byte_end].to_string(),
        });
        if end >= content_lines {
            break;
        }
        w += step;
    }
    chunks
}

/// Largest char boundary `<= i` (so a byte cap never splits a UTF-8 codepoint).
fn floor_char_boundary(s: &str, mut i: usize) -> usize {
    if i >= s.len() {
        return s.len();
    }
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// Chunk a file's raw bytes, or `None` when it is binary, too large, or not
/// valid UTF-8. Beyond the lexical/structural tiers' scan gates, the UTF-8 check
/// is load-bearing: it lets `line_window` run on the original bytes, so every
/// `Chunk.byte_range` indexes the file directly. A lossy decode would insert
/// replacement chars and shift every downstream offset (breaking B4.2 anchors).
pub fn chunk_file(bytes: &[u8], size: usize, overlap: usize) -> Option<Vec<Chunk>> {
    Some(line_window(indexable_text(bytes)?, size, overlap))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snap_to_lines_covers_whole_lines() {
        let text = "abc\ndef\nghi\n";
        let ls = line_starts_of(text);
        // A mid-line range snaps out to the whole lines it touches.
        assert_eq!(snap_to_lines(text, &ls, 1..2), 0..4); // inside "abc" → "abc\n"
        assert_eq!(snap_to_lines(text, &ls, 5..9), 4..12); // "ef\ng" → "def\nghi\n"
        assert_eq!(snap_to_lines(text, &ls, 3..3), 3..3, "empty stays empty");
    }

    #[test]
    fn chunk_span_makes_one_chunk_when_it_fits_and_slices_back() {
        let text = "fn a() {}\nfn b() {}\nfn c() {}\n";
        let ls = line_starts_of(text);
        // A mid-file byte range → one whole-lines chunk with truthful line numbers.
        let cs = chunk_span(text, &ls, 10..19, 40, 10); // the "fn b" line
        assert_eq!(cs.len(), 1);
        assert_eq!(&text[cs[0].byte_range.clone()], cs[0].text);
        assert_eq!(cs[0].text, "fn b() {}\n");
        assert_eq!((cs[0].start_line, cs[0].end_line), (2, 2));
    }

    #[test]
    fn chunk_span_windows_an_oversized_range_and_caps_each() {
        // A many-line body well over the cap: line-windowed into several chunks,
        // each byte-capped, each slicing back, with truthful (offset) line numbers.
        let body: String = (1..=1000).map(|i| format!("body line {i}\n")).collect();
        let text = format!("head\n{body}tail\n");
        let ls = line_starts_of(&text);
        let start = 5; // after "head\n"
        let end = start + body.len();
        let cs = chunk_span(&text, &ls, start..end, 40, 10);
        assert!(cs.len() > 1, "the oversized body is windowed: {}", cs.len());
        assert_eq!(cs[0].start_line, 2, "line numbers are offset onto the file");
        for c in &cs {
            assert!(c.byte_range.len() <= MAX_CHUNK_BYTES);
            assert_eq!(&text[c.byte_range.clone()], c.text);
        }
    }

    #[test]
    fn line_window_chunker_matches_chunk_file() {
        let bytes = b"fn a() {}\nfn b() {}\n";
        let via_trait = LineWindowChunker::new(40, 10).chunk("x.rs", bytes);
        assert_eq!(via_trait, chunk_file(bytes, 40, 10));
        assert!(
            LineWindowChunker::new(40, 10)
                .chunk("x", b"\x00\x00")
                .is_none()
        );
        assert_eq!(LineWindowChunker::new(40, 10).scheme(), "line");
    }

    #[test]
    fn indexable_text_rejects_binary_and_non_utf8() {
        assert!(indexable_text(b"fn a() {}").is_some());
        assert!(indexable_text(b"a\x00b").is_none(), "NUL → binary");
        assert!(indexable_text(b"\xff\xfe").is_none(), "non-UTF-8");
    }

    fn lines(n: usize) -> String {
        (1..=n).map(|i| format!("line {i}\n")).collect()
    }

    #[test]
    fn empty_text_yields_no_chunks() {
        assert!(line_window("", 40, 10).is_empty());
    }

    #[test]
    fn short_text_is_one_chunk_covering_everything() {
        let text = "fn main() {\n    do_thing();\n}\n";
        let cs = line_window(text, 40, 10);
        assert_eq!(cs.len(), 1);
        assert_eq!(cs[0].byte_range, 0..text.len());
        assert_eq!((cs[0].start_line, cs[0].end_line), (1, 3));
        assert_eq!(cs[0].text, text);
    }

    #[test]
    fn no_trailing_newline_is_handled() {
        let text = "a\nb\nc"; // 3 lines, no final newline
        let cs = line_window(text, 40, 10);
        assert_eq!(cs.len(), 1);
        assert_eq!((cs[0].start_line, cs[0].end_line), (1, 3));
        assert_eq!(cs[0].byte_range, 0..text.len());
    }

    #[test]
    fn windows_overlap_and_cover_every_line() {
        let text = lines(100);
        let cs = line_window(&text, 40, 10); // step 30
        // Starts 0,30,60 (0-based) cover lines 1..=100; a 4th window at 90 would
        // be wholly contained in the 3rd, so the loop stops once the end is
        // reached rather than emitting a redundant tail.
        assert_eq!(cs.len(), 3, "{cs:?}");
        assert_eq!((cs[0].start_line, cs[0].end_line), (1, 40));
        assert_eq!((cs[1].start_line, cs[1].end_line), (31, 70));
        assert_eq!((cs[2].start_line, cs[2].end_line), (61, 100));

        // Consecutive windows share `overlap` lines, and together cover 1..=100.
        assert!(
            cs[1].start_line <= cs[0].end_line,
            "adjacent windows overlap"
        );
        assert_eq!(cs[0].end_line - cs[1].start_line + 1, 10, "10-line overlap");

        // Every byte_range slices back to exactly the chunk's own text.
        for c in &cs {
            assert_eq!(&text[c.byte_range.clone()], c.text);
        }
    }

    #[test]
    fn chunk_file_skips_binary_and_non_utf8_and_keeps_byte_ranges_true() {
        assert!(
            chunk_file(b"fn a() {}\x00\x00", 40, 10).is_none(),
            "a NUL byte marks binary — not embedded"
        );
        // Invalid UTF-8 with no NUL is skipped too, so a lossy decode never
        // shifts byte offsets away from the real file bytes.
        assert!(
            chunk_file(b"\xff\nx\n", 40, 10).is_none(),
            "non-UTF-8 skipped"
        );

        let bytes = b"line 1\nline 2\n";
        let cs = chunk_file(bytes, 40, 10).unwrap();
        assert_eq!(cs.len(), 1);
        assert_eq!((cs[0].start_line, cs[0].end_line), (1, 2));
        assert_eq!(
            &bytes[cs[0].byte_range.clone()],
            cs[0].text.as_bytes(),
            "byte_range indexes the original file bytes"
        );
    }

    #[test]
    fn a_giant_single_line_is_byte_capped() {
        // A 50 KB one-liner (minified-JS shape) must not become a 50 KB chunk.
        let text = format!("{}\nnext\n", "x".repeat(50_000));
        let cs = line_window(&text, 40, 10);
        assert!(
            cs.iter().all(|c| c.byte_range.len() <= MAX_CHUNK_BYTES),
            "every chunk is byte-capped: {:?}",
            cs.iter().map(|c| c.byte_range.len()).collect::<Vec<_>>()
        );
        // A capped chunk still slices back exactly (clamp is on a char boundary).
        for c in &cs {
            assert_eq!(&text[c.byte_range.clone()], c.text);
        }
    }

    #[test]
    fn overlap_at_or_above_size_is_clamped_no_infinite_loop() {
        let text = lines(10);
        let cs = line_window(&text, 4, 99); // overlap clamped to 3 → step 1
        assert!(cs.len() >= 2 && cs.len() <= 10);
        assert_eq!((cs[0].start_line, cs[0].end_line), (1, 4));
        assert_eq!((cs[1].start_line, cs[1].end_line), (2, 5));
    }
}
