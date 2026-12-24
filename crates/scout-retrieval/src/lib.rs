//! Scout retrieval spine (B4): the shared embeddings + vector-index engine.
//!
//! Scout semantic search and standalone Keep depend on this shared library.
//! Each consumer owns its payload type and index policy. Keep owns canonical
//! knowledge in its transactional database; retrieval indexes are disposable.
//! The generic APIs do not depend on a server or a repository watcher.
//!
//! Three pieces:
//! - [`Embedder`] — pure-Rust candle BERT embeddings (arctic-embed-xs), loaded
//!   from a locally-provisioned model directory (the download is B4.2; the
//!   runtime is pure-Rust so it cross-compiles to static musl — adr-006).
//! - [`VectorIndex`] / [`FlatIndex`] — a flat cosine index over int8-quantized,
//!   L2-normalized vectors, persisted under a store directory and content-hash
//!   keyed so an unchanged input skips re-embedding.
//! - [`Chunker`] / [`line_window`] — the chunking seam and its language-agnostic
//!   fallback. The tree-sitter *structural* chunker is composed at the server
//!   layer (B4.4), because a shared lower layer may not depend on the
//!   `scout-structural` tier; it reuses [`chunk_span`] to shape declarations.

mod chunk;
mod embed;
mod index;
mod sparse;

pub use chunk::{
    Chunk, Chunker, LineWindowChunker, MAX_CHUNK_BYTES, chunk_file, chunk_span, indexable_text,
    line_starts_of, line_window, snap_to_lines,
};
pub use embed::{
    CandleEmbedder, DeviceKind, DevicePreference, Embedder, FakeEmbedder, Pooling,
    metal_is_compiled_in,
};
pub use index::{
    FlatIndex, VectorIndex, content_hash, content_hash_cancelled, dequantize, quantize,
};
pub use sparse::{SparseIndex, SparseQueryRecord, SparseQueryStats, tokenize};

/// One error type for the whole spine — model/tokenize/embed failures from the
/// candle path, and io/decode failures from the index.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("The retrieval operation stopped.")]
    Cancelled,
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("index decode: {0}")]
    Decode(String),
    #[error("model load: {0}")]
    Model(String),
    #[error("tokenize: {0}")]
    Tokenize(String),
    #[error("embed: {0}")]
    Embed(String),
    #[error("dimension mismatch: expected {expected}, got {got}")]
    Dim { expected: usize, got: usize },
}

pub type Result<T> = std::result::Result<T, Error>;

/// Check cancellation at a cooperative boundary.
pub fn check_cancelled(cancel: &dyn Fn() -> bool) -> Result<()> {
    if cancel() {
        Err(Error::Cancelled)
    } else {
        Ok(())
    }
}

/// Sort bounded runs, then merge with cancellation checks between records.
pub fn sort_by_cancelled<T: Clone>(
    items: &mut Vec<T>,
    compare: impl Fn(&T, &T) -> std::cmp::Ordering,
    cancel: &dyn Fn() -> bool,
) -> Result<()> {
    const RUN: usize = 256;
    check_cancelled(cancel)?;
    for run in items.chunks_mut(RUN) {
        check_cancelled(cancel)?;
        run.sort_by(&compare);
    }
    let mut width = RUN;
    while width < items.len() {
        let mut merged = Vec::with_capacity(items.len());
        for start in (0..items.len()).step_by(width.saturating_mul(2)) {
            let middle = (start + width).min(items.len());
            let end = start
                .saturating_add(width.saturating_mul(2))
                .min(items.len());
            let (mut left, mut right) = (start, middle);
            while left < middle || right < end {
                check_cancelled(cancel)?;
                let take_left = left < middle
                    && (right == end || !compare(&items[left], &items[right]).is_gt());
                let index = if take_left {
                    let index = left;
                    left += 1;
                    index
                } else {
                    let index = right;
                    right += 1;
                    index
                };
                merged.push(items[index].clone());
            }
        }
        *items = merged;
        width = width.saturating_mul(2);
    }
    check_cancelled(cancel)
}

#[cfg(test)]
mod cancellation_tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn cooperative_sort_matches_full_order_and_stops_during_merge() {
        let original: Vec<_> = (0..1024).rev().collect();
        let mut sorted = original.clone();
        sort_by_cancelled(&mut sorted, Ord::cmp, &|| false).unwrap();
        assert_eq!(sorted, (0..1024).collect::<Vec<_>>());
        let calls = Cell::new(0);
        let mut interrupted = original;
        let result = sort_by_cancelled(&mut interrupted, Ord::cmp, &|| {
            calls.set(calls.get() + 1);
            calls.get() > 100
        });
        assert!(matches!(result, Err(Error::Cancelled)));
        assert!(calls.get() < 200);
    }
}
