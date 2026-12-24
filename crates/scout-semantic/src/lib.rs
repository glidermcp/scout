//! Scout semantic tier (B4.2): natural-language / hybrid search behind
//! `find target=semantic`, built on the `scout-retrieval` spine (embedder +
//! flat vector index + BM25 sparse index + line-window chunker). Both indexes
//! cover the same chunk ids, and the tier fuses their rankings.
//!
//! A **tier crate**: the `find` router composes it; it depends *down* onto
//! `scout-retrieval` and `scout-core` and never sideways onto another tier
//! (scout-architecture.md). It owns the code-search payload and the incremental
//! indexing policy (content-hash freshness, per-file chunk families); the spine
//! owns both indexes. The tier degrades, never errors: a missing/unloadable
//! model makes the whole engine unavailable and `find` answers lexically.

mod cache;
mod engine;
mod payload;

pub use cache::EmbeddingCache;
pub use engine::{
    BuildProgress, BuildReport, NoChunks, SemanticEngine, SemanticLoad, SemanticMatch,
    SemanticOutcome, SemanticQuerySnapshot, SemanticStats, resolve_cache_dir,
};

pub use payload::ChunkMeta;
