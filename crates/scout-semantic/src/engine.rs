//! `SemanticEngine`: the code-search tier over the `scout-retrieval` spine.
//!
//! Owns a `FlatIndex<ChunkMeta>` plus a per-file bookkeeping map, and three
//! operations the server drives: `apply` (incremental, from the freshness
//! gate's drained batch), `reconcile` (full-membership warm/catch-up), and
//! `search`. Freshness is per-file, keyed on the file's content hash: an
//! unchanged file is free (no re-embed). Every mutation is **total /
//! non-panicking** — the gate drops a drained batch on panic and the background
//! flusher `catch_unwind`s, so an `unwrap` here would silently lose embeddings.

use crate::cache::{self, EmbeddingCache};
use crate::payload::{ChunkMeta, chunk_id, parse_chunk_id, snippet, version_string};
use scout_core::config::SemanticConfig;
use scout_core::scan::{MAX_SCAN_FILE_BYTES, ScanRead, read_scannable};
use scout_retrieval::{
    CandleEmbedder, Chunk, Chunker, DeviceKind, DevicePreference, Embedder, FlatIndex, SparseIndex,
    VectorIndex, content_hash, content_hash_cancelled, sort_by_cancelled,
};
use std::collections::{HashMap, HashSet};

// The variant `PathPlan::NoChunks` shadows the enum name inside this module.
use NoChunks as NoChunks_;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, RwLock, Weak};
use std::time::{Duration, Instant};

/// How many files one reconcile batch gathers + commits while holding the apply
/// lock. Small enough that an incremental apply (or a shutdown) waits at most one
/// batch even during a cold warm; large enough to amortize the locking.
///
/// It is also the unit of parallelism, since [`SemanticEngine::gather`] plans a
/// batch's files concurrently — a batch smaller than the worker count leaves
/// workers idle by construction.
///
/// So it is sized *from* the worker count rather than fixed: [`FILES_PER_WORKER`]
/// files each. A fixed 256 would be right on a 32-core machine and badly wrong at
/// `load = "low"` or on a two-core one, where a single worker would embed 256
/// files serially while holding the apply lock — sixteen times the old hold,
/// blocking watcher-driven updates and deferring the cancellation check (checked
/// only between batches) for the whole of it. Per-worker work stays bounded at
/// every level, so the lock hold does too.
const FILES_PER_WORKER: usize = 16;

/// Files per reconcile batch for a given worker count.
///
/// Pass the share the work kind can actually be granted, not the pool capacity:
/// background work stops at the interactive reserve, so capacity would size a
/// batch for workers it will never get.
fn reconcile_batch(workers: usize) -> usize {
    workers.max(1).saturating_mul(FILES_PER_WORKER)
}

/// One ranked hit — plain data; the server maps it to the `find` JSON shape and
/// derives `language` from `path` (the tier can't import `scout-lexical`).
#[derive(Debug, Clone, PartialEq)]
pub struct SemanticMatch {
    pub path: String,
    /// 1-based inclusive line range of the matched chunk.
    pub start_line: usize,
    pub end_line: usize,
    pub preview: String,
    /// How highly the two retrieval strategies ranked this chunk — **not** a
    /// similarity, and no longer a cosine.
    ///
    /// `1/(60 + rank)` summed over each leg that ranked it, so it is derived
    /// only from positions. Three consequences follow, and they make it more
    /// useful than a cosine rather than less:
    ///
    /// - **Bounded**: at most `2/60 ≈ 0.0333`, when both legs rank it first.
    /// - **Comparable across queries**: the same pair of positions yields the
    ///   same score in any search, because nothing about the text enters it.
    /// - **Above `1/60 ≈ 0.0167`, both legs found it.** Only that direction
    ///   holds: below it, either leg count is possible, because two legs both
    ///   ranking a chunk near position 100 sum to `2/160` and land under the
    ///   threshold too. A high score is evidence of agreement; a low one is
    ///   evidence of nothing.
    ///
    /// What it does *not* say is how close the text is to the query. A chunk
    /// both legs rank first scores the maximum whether it is a perfect answer
    /// or the best of a bad field.
    pub score: f32,
    /// Whether the lexical leg reached **this** chunk.
    ///
    /// Per match rather than per query, because a scoped search filters the
    /// ranking after it is fused: a query whose only lexical hits fall outside
    /// the scope returns matches carrying nothing but their dense contribution,
    /// and calling that answer `hybrid` would name a tier that did not shape it.
    pub lexical: bool,
}

/// The result of a `search`: ranked matches + whether the index is still warming
/// (or the query failed to embed), which the server surfaces as `meta.partial`.
#[derive(Debug, Clone, PartialEq)]
pub struct SemanticOutcome {
    pub matches: Vec<SemanticMatch>,
    pub partial: bool,
    /// Identity of the exact index and fusion mode used by this search.
    pub ranking_identity: Option<String>,
}

impl SemanticOutcome {
    /// Whether the lexical leg shaped any match **being returned**.
    ///
    /// Derived from the matches rather than from the search, because a scoped
    /// query fuses the whole workspace and then filters: if every lexical hit
    /// falls outside the scope, what comes back is dense-only and must not be
    /// called `hybrid`. A caller that filters further should ask again on what
    /// it kept.
    pub fn fused(matches: &[SemanticMatch]) -> bool {
        matches.iter().any(|m| m.lexical)
    }
}

/// Outcome of bringing the tier up at process start. The `Ready` engine is boxed
/// so the enum stays small (the server moves it straight into an `Arc`).
pub enum SemanticLoad {
    /// Enabled and a model loaded: the tier is available.
    Ready(Box<SemanticEngine>),
    /// `semantic.enabled = false`: the tier is off by config.
    Disabled,
    /// Enabled but no usable model — the reason for `server_status`.
    Unavailable(String),
}

/// Why a member of the workspace holds no vectors.
///
/// Recorded rather than discarded because it is the diagnostic a caller needs
/// and cannot otherwise get: every finding this session came from running a
/// build and reading the results back. *"94 of your 342 files are binary and
/// one is a generated manifest"* is the sentence that lets someone act.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoChunks {
    /// The chunker refused the path: the built-in low-signal list, or the
    /// repository's own `semantic.exclude`.
    Filtered,
    /// Binary by the 8 KiB sniff.
    Binary,
    /// Over `MAX_SCAN_FILE_BYTES`.
    Oversized,
    /// Read as text but yielded nothing — empty, or not valid UTF-8.
    Empty,
}

impl NoChunks {
    pub fn as_str(self) -> &'static str {
        match self {
            NoChunks::Filtered => "filtered",
            NoChunks::Binary => "binary",
            NoChunks::Oversized => "oversized",
            NoChunks::Empty => "empty",
        }
    }
}

/// What one [`apply`](SemanticEngine::apply) or
/// [`reconcile`](SemanticEngine::reconcile) actually did.
///
/// The counts are **what this run embedded**, not what the store holds. The
/// distinction is the whole point: a restart from a valid persisted store runs
/// a full reconcile, matches every content hash, and embeds nothing — so a
/// build measurement taken from the store's size would report a several-second
/// validation as a build of the entire repository, and the warm restarts (many)
/// would bury the cold builds (one per repository) in any trend drawn from it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BuildReport {
    /// Files read, chunked and embedded by this run.
    pub embedded_files: usize,
    /// Chunks those files produced.
    pub embedded_chunks: usize,
    /// Whether the index changed at all. Broader than the counts above: a
    /// removal, or a file newly recorded as holding no chunks, changes the
    /// index without embedding anything.
    pub changed: bool,
    /// Embedding-cache hits during this run: files whose vectors were read from
    /// the shared content-addressed cache instead of embedded. `hits / (hits +
    /// misses)` is the number that tells whether a worktree/re-load was cheap and
    /// justifies Slice 3's eviction/ETA work.
    pub cache_hits: u64,
    /// Embedding-cache misses during this run: files that had to be embedded and
    /// were then written through to the cache.
    pub cache_misses: u64,
}

impl BuildReport {
    /// Whether this run embedded anything — i.e. whether a build happened.
    pub fn built_anything(&self) -> bool {
        self.embedded_files > 0
    }
}

/// What the semantic tier did to this workspace, for `server_status`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemanticStats {
    /// Vectors in the store.
    pub chunks: usize,
    /// Chunks the lexical index holds.
    ///
    /// Normally equal to `chunks`. Lower means the lexical leg is still being
    /// rebuilt — a store from before hybrid, or one whose tokenizer version
    /// moved — during which `find` answers from the dense leg alone and says so
    /// in `route.tier`. Worth reporting because otherwise "hybrid is not
    /// answering" and "hybrid has nothing indexed yet" look identical.
    pub lexical_chunks: usize,
    /// Files that produced at least one vector.
    pub embedded_files: usize,
    /// Files the tier has looked at. Below the workspace membership while a
    /// cold build is still running, which is what makes it a progress signal.
    pub examined_files: usize,
    /// `(reason, count)` for every file holding no vectors, sorted by reason.
    pub withdrawn: Vec<(String, usize)>,
    /// Whether [`withdrawn`](Self::withdrawn) is a census or a running total.
    ///
    /// A withdrawn file holds no vectors, so it leaves no record in the
    /// persisted store and [`rebuild_file_map`] cannot restore it: after a
    /// restart the counts start at zero and refill only as the reconcile
    /// re-examines each path. That reconcile runs behind a store that already
    /// reports `Ready`, so without this the answer "nothing is filtered in your
    /// repository" is indistinguishable from "I have not looked yet".
    pub withdrawn_complete: bool,
    /// `(path, chunks)` for the files costing the most, largest first. One file
    /// can dominate an entire build — 2.9× the share a worker carries, in the
    /// case that prompted this — and naming it is what lets someone act.
    pub costliest: Vec<(String, u32)>,
}

/// Per-file bookkeeping: the file's content hash (for the O(1) skip decision)
/// and its chunk count (to reconstruct the id family for deletion). Rebuilt from
/// the persisted store on open.
struct FileEntry {
    hash: [u8; 32],
    chunks: u32,
    /// Why this file has no chunks, when it has none. `None` for a file that
    /// produced vectors, and for an entry rebuilt from the persisted store —
    /// zero-chunk files hold no records, so a restart re-examines them and
    /// fills this in again.
    no_chunks: Option<NoChunks>,
}

struct Inner {
    revision: u64,
    index: FlatIndex<ChunkMeta>,
    /// The lexical half of the ranking, over the same chunks and keyed by the
    /// same ids, so fusing the two is a join rather than a reconciliation.
    ///
    /// Its version is its own and its file is its own, which is what lets a
    /// tokenizer change — or this index simply being absent, as it is for every
    /// store built before hybrid shipped — rebuild it by re-chunking and
    /// **never** by re-embedding.
    sparse: SparseIndex<ChunkMeta>,
    files: HashMap<String, FileEntry>,
}

/// The identity of the lexical index: chunk boundaries plus tokenizer.
///
/// Bump `TOKENIZER_VERSION` whenever [`scout_retrieval::tokenize`] changes what
/// it emits. A content hash cannot see that, exactly as it cannot see a chunker
/// change — the terms would silently describe a scheme no longer in use.
/// `v2` because this branch changed emission twice after `v1`: acronym
/// boundaries split (`HTTPRequest` became http + request), and the camelCase
/// fold became Unicode rather than ASCII. Any store built from an earlier commit
/// of this work holds the old terms, and a matching version would keep them.
const TOKENIZER_VERSION: &str = "bm25-v2";

fn sparse_version(scheme: &str, filter: &str) -> String {
    if filter.is_empty() {
        format!("{TOKENIZER_VERSION}:{scheme}")
    } else {
        format!("{TOKENIZER_VERSION}:{scheme}:{filter}")
    }
}

static NEXT_ENGINE_ID: AtomicU64 = AtomicU64::new(1);

struct SharedModel<T> {
    embedder: Weak<T>,
    note: Option<String>,
}
static EMBEDDERS: LazyLock<Mutex<HashMap<String, SharedModel<CandleEmbedder>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
fn acquire_model<T>(
    registry: &mut HashMap<String, SharedModel<T>>,
    fingerprint: &str,
    requested: &str,
    load: impl FnOnce() -> Result<(T, DeviceKind, Option<String>), String>,
) -> Result<(Arc<T>, Option<String>), String> {
    registry.retain(|_, model| model.embedder.strong_count() > 0);
    let key = format!("{fingerprint}:{requested}");
    if let Some(model) = registry.get(&key).and_then(|model| {
        model
            .embedder
            .upgrade()
            .map(|embedder| (embedder, model.note.clone()))
    }) {
        return Ok(model);
    }
    let (loaded, kind, note) = load()?;
    let resolved = format!("{fingerprint}:{}", kind.as_str());
    let embedder = registry
        .get(&resolved)
        .and_then(|model| model.embedder.upgrade())
        .unwrap_or_else(|| Arc::new(loaded));
    registry.insert(
        resolved,
        SharedModel {
            embedder: Arc::downgrade(&embedder),
            note: None,
        },
    );
    registry.insert(
        key,
        SharedModel {
            embedder: Arc::downgrade(&embedder),
            note: note.clone(),
        },
    );
    Ok((embedder, note))
}

struct SharedEmbedder(Arc<CandleEmbedder>);
impl Embedder for SharedEmbedder {
    fn dim(&self) -> usize {
        self.0.dim()
    }
    fn embed_documents(&self, texts: &[String]) -> scout_retrieval::Result<Vec<Vec<f32>>> {
        self.0.embed_documents(texts)
    }
    fn embed_query(&self, query: &str) -> scout_retrieval::Result<Vec<f32>> {
        self.0.embed_query(query)
    }
    fn embed_query_cancelled(
        &self,
        query: &str,
        cancel: &dyn Fn() -> bool,
    ) -> scout_retrieval::Result<Vec<f32>> {
        self.0.embed_query_cancelled(query, cancel)
    }
}

pub struct SemanticQuerySnapshot {
    pub identity: String,
    pub owned_identity: String,
    pub engine_id: u64,
    pub vector_space: String,
    pub dense: Vec<(String, f32, ChunkMeta)>,
    pub sparse_stats: scout_retrieval::SparseQueryStats,
    pub sparse: Vec<scout_retrieval::SparseQueryRecord<ChunkMeta>>,
    pub sparse_ready: bool,
}

pub struct SemanticEngine {
    instance: u64,
    vector_space: String,
    root: PathBuf,
    vectors_dir: PathBuf,
    embedder: Box<dyn Embedder + Send + Sync>,
    /// How files are split into embeddable units. Injected so the server can
    /// supply a grammar-aware chunker without this crate depending on
    /// `scout-structural`; its `scheme()` is part of the store version, so a
    /// change of chunker forces a re-embed.
    chunker: Box<dyn Chunker>,
    /// Index + file map. `search` only ever takes the read lock, so it is never
    /// blocked by embedding; a commit takes a brief write lock.
    inner: RwLock<Inner>,
    /// Serializes an apply's gather+commit against every other apply. Load-bearing
    /// for correctness, not just efficiency: a plan is computed from a snapshot,
    /// so committing it while a fresher apply has already changed the same path
    /// would resurrect the stale chunks — and with no pending watcher event left,
    /// they would stay stale until the next edit. `reconcile` therefore runs in
    /// batches rather than holding this across a whole cold warm.
    apply_mu: Mutex<()>,
    warming: AtomicBool,
    dirty: AtomicBool,
    /// Whether a full-membership [`reconcile`](Self::reconcile) has run to
    /// completion since this engine was constructed — i.e. whether every
    /// in-scope path has been examined at least once *by this process*.
    ///
    /// Always false at construction, including when a complete store is loaded
    /// from disk: zero-chunk files hold no records there, so the reasons they
    /// were withdrawn do not survive a restart and have to be recomputed.
    examined_everything: AtomicBool,
    /// Whether the lexical leg may join the fusion yet. False while a complete
    /// dense index sits beside a lexical one this process is still rebuilding,
    /// and false again if a completed reconcile leaves the two holding different
    /// numbers of records — see the comments where it is set and cleared. The
    /// tier answers dense-only meanwhile, which is what it did before hybrid.
    sparse_ready: AtomicBool,
    /// Whether the store held no vectors when this engine opened. See
    /// [`started_empty`](Self::started_empty) — not the same as `warming`.
    started_empty: bool,
    /// The shared allowance `gather` leases workers from, and which also sizes a
    /// reconcile batch. Shared with the lexical tier so a cold build and a
    /// concurrent query cannot each take the configured level.
    pool: std::sync::Arc<scout_core::pool::WorkerPool>,
    /// The device the embedder resolved to, for `server_status`. A test or DI
    /// embedder has none, so the field defaults to the CPU.
    device: DeviceKind,
    /// Why the device is not the one the config asked for. `None` when it is.
    device_note: Option<String>,
    /// The shared content-addressed embedding cache, or `None` when it is
    /// disabled or its home dir could not be resolved. Consulted before every
    /// embed and written through after every fresh one, so a re-build over content
    /// already embedded — a fresh worktree, a re-load — reads vectors from disk
    /// instead of recomputing them. Fail-open: a miss is just a fresh embed.
    cache: Option<EmbeddingCache>,
    /// Live build-progress counters, in on-disk file bytes, for the inline
    /// `find` ETA and `server_status`. `total_bytes` is the workspace the
    /// current [`reconcile`](Self::reconcile) set out to examine; `processed_bytes`
    /// is what it has finished. Bytes, not files, because the largest-first draw
    /// order makes an early file-count rate systematically wrong. Examined, not
    /// embedded: a cache hit is still work done, so a near-total-cache-hit re-load
    /// advances smoothly instead of sitting at zero and then jumping to done.
    total_bytes: AtomicU64,
    processed_bytes: AtomicU64,
    /// When the current reconcile started, for the measured ETA. `None` until the
    /// first reconcile stamps it. Read only while the tier is warming.
    warming_started: Mutex<Option<Instant>>,
    /// Held by the one reconcile that owns the progress counters above. A second
    /// concurrent reconcile — a `sync {full}` during the warm — would otherwise
    /// reset and add to the same counters, overshooting or stalling the reported
    /// progress. The loser skips the bookkeeping; the owner's numbers stay coherent.
    progress_lock: Mutex<()>,
    /// Set once, under `apply_mu`, when idle eviction hands this engine's
    /// store off via [`quiesce_and_persist`](Self::quiesce_and_persist). A writer
    /// that took a slot snapshot before eviction can still reach [`apply_reporting`]
    /// afterwards — it acquires `apply_mu` after quiesce releases it — and its
    /// writes would be lost (the engine is detached) while holding the model
    /// resident for the whole apply. Checked under `apply_mu`: a retired engine
    /// no-ops the apply. The dropped batch is bounded — the re-warm reconcile
    /// covers it — exactly as the query-snapshot re-check is.
    retired: AtomicBool,
}

/// A snapshot of a warming build's progress, in on-disk file bytes. Read by the
/// server to compute the inline `find` ETA and mirror it into `server_status`.
#[derive(Debug, Clone, Copy)]
pub struct BuildProgress {
    /// Bytes the current reconcile set out to examine (the workspace).
    pub total_bytes: u64,
    /// Bytes it has finished examining (embedded or served from cache).
    pub processed_bytes: u64,
    /// Time since the reconcile started, or `None` before the first one.
    pub elapsed: Option<Duration>,
}

/// Map the config's device name onto the retrieval spine's own preference type.
///
/// The two enums stay separate on purpose: `scout-core` owns the config
/// vocabulary and must not depend on the spine, and the spine must not depend on
/// the config. This function is the one seam between them.
fn device_preference(device: scout_core::config::SemanticDevice) -> DevicePreference {
    use scout_core::config::SemanticDevice;
    match device {
        SemanticDevice::Auto => DevicePreference::Auto,
        SemanticDevice::Cpu => DevicePreference::Cpu,
        SemanticDevice::Metal => DevicePreference::Metal,
    }
}

/// A unit of work computed off the write lock (embedding is slow), applied under it.
enum PathPlan {
    /// Path is gone/unreadable (or a deleted directory): delete its chunk family
    /// and, if it names a directory, every indexed file beneath it.
    Remove(String),
    /// File exists but yields no chunks (empty, binary, oversized, non-UTF-8):
    /// drop any stale chunks and remember the hash so it isn't re-read every apply.
    NoChunks {
        path: String,
        hash: [u8; 32],
        reason: NoChunks_,
    },
    /// File chunked and embedded: upsert the family, drop any stale tail on shrink.
    Embed {
        path: String,
        hash: [u8; 32],
        chunks: Vec<Chunk>,
        vectors: Vec<Vec<f32>>,
        /// The vectors came from the embedding cache, not a fresh embed. The
        /// commit path treats it identically (the store record is the same), but
        /// the build report counts it as a cache hit rather than embedded work, so
        /// a pure-cache worktree does not report as having embedded every file.
        from_cache: bool,
    },
    /// The vectors are current but the lexical index has never seen this file:
    /// index its terms and leave the embeddings alone.
    ///
    /// This is what makes hybrid free to adopt. Every store built before the
    /// lexical leg existed has valid vectors and no `sparse.bin`, and rebuilding
    /// it costs a read and a chunk per file — the cheap part of a reconcile.
    /// Embedding is what costs minutes, and this plan never does it.
    SparseOnly {
        path: String,
        hash: [u8; 32],
        chunks: Vec<Chunk>,
    },
}

impl SemanticEngine {
    /// Production entry point (called once at `AppState::build`). Never panics
    /// and never returns an `Err` that would fail the server: any model/store
    /// problem degrades to `Disabled`/`Unavailable`, and `find` answers lexically.
    pub fn load(
        root: &Path,
        cfg: &SemanticConfig,
        vectors_dir: &Path,
        chunker: Box<dyn Chunker>,
        pool: std::sync::Arc<scout_core::pool::WorkerPool>,
    ) -> SemanticLoad {
        if !cfg.enabled {
            return SemanticLoad::Disabled;
        }
        let Some(dir) = scout_core::model::resolve_model_dir(cfg) else {
            return SemanticLoad::Unavailable(
                "no model directory (set semantic.model-path or a home dir)".to_string(),
            );
        };
        if !scout_core::model::model_files_present(&dir) {
            return SemanticLoad::Unavailable(format!(
                "no local model installed at {}",
                dir.display()
            ));
        }
        let fingerprint = model_fingerprint(&dir);
        let preference = device_preference(cfg.device);
        let requested = if preference == DevicePreference::Metal {
            "metal"
        } else {
            "cpu"
        };
        if fingerprint.is_empty() {
            return SemanticLoad::Unavailable("Cannot verify the local model artifacts.".into());
        }
        let mut registry = EMBEDDERS.lock().unwrap_or_else(|error| error.into_inner());
        let (embedder, note) = match acquire_model(&mut registry, &fingerprint, requested, || {
            let loaded = CandleEmbedder::load_on(&dir, preference)
                .map_err(|error| format!("model load failed: {error}"))?;
            let kind = loaded.device_kind();
            let note = loaded.device_note().map(str::to_string);
            Ok((loaded, kind, note))
        }) {
            Ok(model) => model,
            Err(error) => return SemanticLoad::Unavailable(error),
        };
        drop(registry);
        let device = (embedder.device_kind(), note);
        let cache_dir = resolve_cache_dir(cfg);
        SemanticLoad::Ready(Box::new(Self::assemble(
            root,
            vectors_dir,
            Box::new(SharedEmbedder(embedder)) as Box<dyn Embedder + Send + Sync>,
            chunker,
            &cfg.model,
            &fingerprint,
            pool,
            device,
            cache_dir,
            cfg.embed_cache_cap_bytes,
        )))
    }

    /// Test/DI entry point: any embedder + chunker, no model dir, no candle, and
    /// no embedding cache. [`Self::with_embedder_cached`] adds one.
    pub fn with_embedder(
        root: &Path,
        vectors_dir: &Path,
        embedder: Box<dyn Embedder + Send + Sync>,
        chunker: Box<dyn Chunker>,
        model_id: &str,
    ) -> SemanticEngine {
        Self::with_embedder_cached(root, vectors_dir, embedder, chunker, model_id, None, 0)
    }

    /// [`Self::with_embedder`] with a content-addressed embedding cache rooted at
    /// `cache_dir` (before the namespace) and capped at `cache_cap_bytes`. A
    /// `None` dir or a `0` cap runs without a cache.
    pub fn with_embedder_cached(
        root: &Path,
        vectors_dir: &Path,
        embedder: Box<dyn Embedder + Send + Sync>,
        chunker: Box<dyn Chunker>,
        model_id: &str,
        cache_dir: Option<PathBuf>,
        cache_cap_bytes: u64,
    ) -> SemanticEngine {
        // Test/DI callers get the machine's parallelism rather than a load
        // level: they have no `ScoutConfig`, and running the parallel path is
        // what makes the tests cover it.
        let pool = scout_core::pool::WorkerPool::new(
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1),
        );
        // A test/DI embedder runs on no device at all; the CPU is the honest
        // answer and the one `server_status` reports.
        Self::assemble(
            root,
            vectors_dir,
            embedder,
            chunker,
            model_id,
            // No real weights behind a test/DI embedder, so no fingerprint.
            "",
            pool,
            (DeviceKind::Cpu, None),
            cache_dir,
            cache_cap_bytes,
        )
    }

    /// `device` is passed in rather than patched on afterwards: the `Embedder`
    /// trait is device-agnostic, so only the caller that built the concrete
    /// embedder knows the answer. A constructor that forgot to set it would
    /// otherwise report the CPU for a GPU build, and nothing would catch it.
    #[allow(clippy::too_many_arguments)]
    fn assemble(
        root: &Path,
        vectors_dir: &Path,
        embedder: Box<dyn Embedder + Send + Sync>,
        chunker: Box<dyn Chunker>,
        model_id: &str,
        // A fingerprint of the actual model weights (empty for a test embedder),
        // folded into the cache namespace so a custom `model-path` with the same
        // model name cannot read the built-in model's cached vectors.
        model_fingerprint: &str,
        pool: std::sync::Arc<scout_core::pool::WorkerPool>,
        device: (DeviceKind, Option<String>),
        // The shared embedding cache root (before the namespace), or `None` to run
        // without a cache; and its disk cap in bytes (`0` also disables it).
        cache_dir: Option<PathBuf>,
        cache_cap_bytes: u64,
    ) -> SemanticEngine {
        let dim = embedder.dim();
        // The store version pins the vector space AND the chunk boundaries: a
        // model/dim swap OR a chunker-scheme change means the stored vectors no
        // longer describe what the current config would produce, and content
        // hashes cannot see either — so a mismatch discards the store and
        // re-embeds (FlatIndex::new doc).
        let mut version = version_string(model_id, dim, chunker.scheme(), &chunker.filter_id());
        if !model_fingerprint.is_empty() {
            version.push_str(":artifacts:");
            version.push_str(model_fingerprint);
        }
        let index = match FlatIndex::<ChunkMeta>::open(vectors_dir) {
            Ok(ix) if ix.version() == version => ix,
            _ => FlatIndex::new(dim, version),
        };
        // Opened separately and judged separately. A store from before hybrid
        // has no `sparse.bin` at all, and that must cost a re-chunk rather than
        // a re-embed — so a miss here never touches `index`.
        //
        // **But a dense reset takes the lexical index with it.** `files` is
        // rebuilt from the vector store, so when that store is discarded — a
        // model or dim change, or corruption — the file map comes back empty and
        // `prune_to` has nothing to prune against. A surviving lexical index
        // would keep records for files since deleted and chunk tails since
        // shrunk, invisible to every later reconcile, distorting document
        // frequencies and average length and appearing in live results forever.
        // Nothing is lost by dropping it: a dense reset re-embeds the whole
        // workspace anyway, so the re-chunk it costs is already being paid.
        let sparse_version = sparse_version(chunker.scheme(), &chunker.filter_id());
        let dense_was_reset = index.is_empty();
        let opened_sparse = SparseIndex::<ChunkMeta>::open(vectors_dir);
        let sparse_kept =
            matches!(&opened_sparse, Ok(ix) if !dense_was_reset && ix.version() == sparse_version);
        let sparse = match opened_sparse {
            Ok(ix) if sparse_kept => ix,
            _ => SparseIndex::new(sparse_version),
        };
        let files = rebuild_file_map(&index);
        // "Warming" means the index does not describe the whole workspace yet.
        // Being non-empty does not prove otherwise: a cold warm interrupted after
        // a periodic flush leaves a *partial* store on disk, and trusting it would
        // serve a fraction of the repo while claiming to be complete. Only a warm
        // that ran to completion stamps the marker, so a store without one is
        // rebuilt — including the case where an older scout wrote it.
        let started_empty = index.len() == 0;
        let cold = started_empty || !warm_marker_matches(vectors_dir, index.version());
        // **The lexical leg stays out until it covers what the dense leg does.**
        // A store written before hybrid, or one whose tokenizer version moved,
        // opens with a complete dense index, its warm marker intact — so `cold`
        // is false and the tier answers at once — beside an *empty* lexical one
        // that the reconcile then fills in batches. Fusing during that window
        // would rank against a corpus that is still arriving: the document
        // frequencies and the average length that BM25 divides by describe a
        // fraction of the workspace, the answer changes as batches land, and
        // `partial` says false throughout because the dense index really is
        // complete. Answering dense-only until the reconcile finishes is the
        // honest version of that state, and it is exactly what every store
        // returned before this change.
        //
        // A cold store needs no gate: `warming` already reports that neither leg
        // covers the workspace yet, which is the same claim about both.
        let sparse_ready = sparse_kept || cold;
        // The cache namespace pins every input that changes how bytes map to
        // vectors — model name + weight fingerprint, dim, chunker scheme, and the
        // chunk window — but *not* the admission filter, so roots with different
        // exclude globs still share it. `None` dir (disabled, or an unresolvable
        // home) → no cache, and the engine always embeds, as it did before.
        let cache = cache_dir.map(|root| {
            let ns = cache::namespace(
                model_id,
                model_fingerprint,
                dim,
                chunker.scheme(),
                &chunker.chunk_window_id(),
            );
            EmbeddingCache::new(root, ns, dim, cache_cap_bytes)
        });
        SemanticEngine {
            instance: NEXT_ENGINE_ID.fetch_add(1, Ordering::Relaxed),
            vector_space: format!("{model_id}:{model_fingerprint}:{dim}"),
            root: root.to_path_buf(),
            vectors_dir: vectors_dir.to_path_buf(),
            embedder,
            chunker,
            inner: RwLock::new(Inner {
                revision: 0,
                index,
                sparse,
                files,
            }),
            apply_mu: Mutex::new(()),
            warming: AtomicBool::new(cold),
            sparse_ready: AtomicBool::new(sparse_ready),
            dirty: AtomicBool::new(false),
            examined_everything: AtomicBool::new(false),
            started_empty,
            pool,
            device: device.0,
            device_note: device.1,
            cache,
            total_bytes: AtomicU64::new(0),
            processed_bytes: AtomicU64::new(0),
            warming_started: Mutex::new(None),
            progress_lock: Mutex::new(()),
            retired: AtomicBool::new(false),
        }
    }

    /// The device the embedding pass runs on, and why it is not the requested
    /// one. `server_status` reports both, so a user can tell a GPU build from a
    /// CPU build without reading the logs.
    pub fn device(&self) -> (&'static str, Option<&str>) {
        (self.device.as_str(), self.device_note.as_deref())
    }

    /// Whether this engine opened with no vectors at all, so the build that
    /// follows starts from nothing.
    ///
    /// Narrower than [`is_warming`](Self::is_warming), and deliberately so. A
    /// warm that was cut short leaves a *partial* store with no completion
    /// marker: the next start is warming, but its reconcile embeds only the
    /// files the previous run did not reach. Calling that a cold build would
    /// report a fraction of the work as if it were the whole of it.
    pub fn started_empty(&self) -> bool {
        self.started_empty
    }

    /// A snapshot of the current build's progress, in on-disk file bytes, for the
    /// inline `find` ETA and `server_status`. Meaningful only while the tier
    /// is warming; the caller gates on that and ignores it once the tier is ready.
    pub fn progress(&self) -> BuildProgress {
        let elapsed = self
            .warming_started
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .map(|t| t.elapsed());
        BuildProgress {
            total_bytes: self.total_bytes.load(Ordering::Relaxed),
            processed_bytes: self.processed_bytes.load(Ordering::Relaxed),
            elapsed,
        }
    }

    /// Freshness-gate apply over a drained batch of changed paths. Total /
    /// non-panicking; content-hash keyed (unchanged files are skipped). Returns
    /// whether it planned any work — the gate ignores this (semantic does not
    /// drive `indexRevision`); the real effects are mutating the index + `dirty`.
    /// Apply a change batch.
    ///
    /// `work` is not defaulted, and every entry point below takes it for the
    /// same reason: whether someone is waiting is knowable only at the call
    /// site, and a default is a decision made by whoever forgot. Three separate
    /// caller-wait paths reached the pool as background work that way — a query
    /// draining the freshness gate, an explicit `sync {full: true}`, and the
    /// membership resync after an ignore-rule edit — each holding the
    /// interactive reserve idle for nobody while the caller waited on it.
    ///
    /// [`Work::Interactive`](scout_core::pool::Work::Interactive) whenever a
    /// caller is blocked on the result; [`Work::Background`] for the warmer and
    /// the flusher, which nobody is waiting on.
    pub fn apply(&self, changed: &[String], work: scout_core::pool::Work) -> bool {
        let changed = self.apply_reporting(changed, work).changed;
        // An incremental apply writes cache entries too, so keep the shared cache
        // bounded between full reconciles — throttled, so a single-file save does
        // not walk the whole cache root.
        if let Some(c) = &self.cache {
            c.enforce_cap_if_due();
        }
        changed
    }

    /// [`apply`](Self::apply), also counting what it embedded — the number a
    /// build measurement needs and `changed` cannot give, since a removal and a
    /// newly-recorded zero-chunk file both set it without embedding anything.
    fn apply_reporting(&self, changed: &[String], work: scout_core::pool::Work) -> BuildReport {
        self.apply_reporting_cancelled(changed, work, &|| false)
    }

    fn apply_reporting_cancelled(
        &self,
        changed: &[String],
        work: scout_core::pool::Work,
        cancel: &dyn Fn() -> bool,
    ) -> BuildReport {
        // Gather + commit under one lock: a plan reflects the state observed at
        // gather time, so committing it after a fresher apply changed the same
        // path would clobber the newer state with stale chunks.
        let _serialize = loop {
            if cancel() {
                return BuildReport::default();
            }
            match self.apply_mu.try_lock() {
                Ok(guard) => break guard,
                Err(std::sync::TryLockError::Poisoned(error)) => break error.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => {
                    std::thread::sleep(std::time::Duration::from_millis(1))
                }
            }
        };
        // A late writer that snapshotted this engine before idle eviction
        // reaches here after `quiesce_and_persist` retired it. Its writes would be
        // lost (the store was handed off) and its work would pin the model — so
        // no-op. The dropped batch is bounded: the re-warm reconcile covers it.
        if self.retired.load(Ordering::Acquire) {
            return BuildReport::default();
        }
        let plan = self.gather_cancelled(changed, work, cancel);
        if plan.is_empty() {
            return BuildReport::default();
        }
        let mut report = BuildReport {
            changed: true,
            ..BuildReport::default()
        };
        {
            let mut inner = self.inner.write().unwrap_or_else(|e| e.into_inner());
            for item in plan {
                if let PathPlan::Embed {
                    chunks, from_cache, ..
                } = &item
                {
                    // A cache hit lands in the store the same way but embedded
                    // nothing: it is a hit, not embedded work, so the index_build
                    // counts keep meaning "what this run embedded".
                    if *from_cache {
                        report.cache_hits += 1;
                    } else {
                        report.embedded_files += 1;
                        report.embedded_chunks += chunks.len();
                        report.cache_misses += 1;
                    }
                }
                commit(&mut inner, item);
            }
            inner.revision += 1;
        }
        self.dirty.store(true, Ordering::Relaxed);
        report
    }

    /// Full-membership reconcile (startup warm + `sync {full}`): drop indexed
    /// paths no longer in `files`, then re-check every member. Total /
    /// non-panicking; content-hash freshness means only stale/new files are
    /// re-embedded, so a restart from a persisted store is cheap.
    ///
    /// Runs in [`reconcile_batch`]-sized batches, each an atomic apply, so a cold
    /// warm never blocks an incremental apply for more than one batch and never
    /// commits a plan against state a fresher apply already changed. `cancel` is
    /// polled between batches so shutdown need not wait out a long embed.
    /// Returns what the run actually did, so a caller measuring the build cost
    /// can tell a cold build from the far more common warm restart, where every
    /// content hash matches and nothing is embedded at all.
    pub fn reconcile(
        &self,
        files: &[String],
        cancel: &dyn Fn() -> bool,
        work: scout_core::pool::Work,
    ) -> BuildReport {
        // Own the progress counters for this run, or run without touching them if
        // another reconcile already does (try_lock, held for the whole run — never
        // blocks a second reconcile, it just skips the bookkeeping). Stamp the
        // denominator (the whole workspace, in file bytes) and restart the clock, so
        // an inline `find` ETA measures this build from zero.
        let progress = self.progress_lock.try_lock().ok();
        if progress.is_some() {
            let total: u64 = files
                .iter()
                .map(|f| plan_cost(&self.root, self.chunker.as_ref(), f))
                .sum();
            self.total_bytes.store(total, Ordering::Relaxed);
            self.processed_bytes.store(0, Ordering::Relaxed);
            *self
                .warming_started
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
        }
        let mut report = BuildReport {
            changed: self.prune_to(files),
            ..BuildReport::default()
        };
        let mut all_batches_ran = true;
        for batch in files.chunks(reconcile_batch(self.pool.share_for(work))) {
            if cancel() {
                all_batches_ran = false;
                break;
            }
            // The warmer's bring-up build passes Background here; an explicit
            // `sync {full: true}` passes Interactive, because the caller is
            // blocked on it and the reserve would otherwise sit idle for the
            // whole resync with no other query to use it.
            let batch_report = self.apply_reporting_cancelled(batch, work, cancel);
            if cancel() {
                all_batches_ran = false;
                break;
            }
            report.changed |= batch_report.changed;
            report.embedded_files += batch_report.embedded_files;
            report.embedded_chunks += batch_report.embedded_chunks;
            // Cache hits/misses are counted from each batch's own plans, so this
            // run's hit-rate reflects exactly what it processed — a concurrent
            // watcher apply between batches cannot bleed into it.
            report.cache_hits += batch_report.cache_hits;
            report.cache_misses += batch_report.cache_misses;
            // This batch is examined; advance the progress numerator by its bytes,
            // but only for the reconcile that owns the counters.
            if progress.is_some() {
                let done: u64 = batch
                    .iter()
                    .map(|f| plan_cost(&self.root, self.chunker.as_ref(), f))
                    .sum();
                self.processed_bytes.fetch_add(done, Ordering::Relaxed);
            }
        }
        if all_batches_ran {
            // Every in-scope path has now been examined by this process, so the
            // withdrawal reasons — which no store can persist — are a census.
            self.examined_everything.store(true, Ordering::Relaxed);
            // The lexical leg joins only if it now holds a record per vector.
            //
            // A completed run is **not** the same claim. `gather` contains a
            // panicking `plan_for` to the file that caused it, so a batch can
            // succeed while quietly dropping one — and a dropped `SparseOnly`
            // plan is the case that matters, because that file is already in the
            // dense store and would simply never reach this one. Comparing the
            // two lengths tests the property the gate asserts instead of a proxy
            // for it, and costs two reads: `commit` writes both indexes together
            // and `remove_path_family` deletes from both, so any drift is the
            // lexical side being short.
            let covered = {
                let inner = self.inner.read().unwrap_or_else(|e| e.into_inner());
                inner.sparse.len() == inner.index.len()
            };
            self.sparse_ready.store(covered, Ordering::Relaxed);
        }
        if let Some(c) = self.cache.as_ref() {
            // Bound the shared cache now that this build's write-throughs have
            // populated it. Runs at the reconcile boundary, not per file — it
            // walks the whole cache root.
            c.enforce_cap();
        }
        report
    }

    /// Re-align the index with the authoritative lexical membership after a
    /// re-scope — an ignore rule changed, or files appeared/vanished. Drops
    /// anything no longer a member (so a file newly covered by `.gitignore` stops
    /// being semantically searchable) and embeds members the tier has never seen
    /// (a file an ignore edit just revealed). Cheap: pruning is I/O-free and only
    /// genuinely-new paths are read, so the common "one file changed" case does
    /// no extra work.
    pub fn sync_membership(&self, files: &[String], work: scout_core::pool::Work) -> bool {
        let mut changed = self.prune_to(files);
        let unknown: Vec<String> = {
            let inner = self.inner.read().unwrap_or_else(|e| e.into_inner());
            files
                .iter()
                .filter(|p| !inner.files.contains_key(p.as_str()))
                .cloned()
                .collect()
        };
        // An ignore-rule edit can reveal a whole subtree, and a query or `sync`
        // reaches here with its caller waiting — so this embed inherits the
        // caller's work kind rather than assuming nobody is on the other end.
        for batch in unknown.chunks(reconcile_batch(self.pool.share_for(work))) {
            changed |= self.apply(batch, work);
        }
        changed
    }

    /// Drop chunks for every recorded path the chunker no longer admits.
    ///
    /// Run this **before the tier is published**, not only as part of the
    /// reconcile. Adding a name to the built-in low-signal list needs no store
    /// version bump — `plan_for` asks `admits` before it hashes, so the reconcile
    /// prunes the file on the next start — but the reconcile runs *after*
    /// `SemanticSlot::install`, and a warm store installs as `Ready` at once.
    /// Without this pass, the first start after such an upgrade answers queries
    /// from the payloads it is in the middle of withdrawing, for as long as the
    /// sweep takes on a large repository.
    ///
    /// I/O-free: admission is a question about the path, and the file map already
    /// holds every path with chunks. Nothing here reads or embeds.
    pub fn prune_withdrawn(&self) -> bool {
        let _serialize = self.apply_mu.lock().unwrap_or_else(|e| e.into_inner());
        let mut inner = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let withdrawn: Vec<String> = inner
            .files
            .keys()
            .filter(|p| !self.chunker.admits(p))
            .cloned()
            .collect();
        if withdrawn.is_empty() {
            return false;
        }
        // One pass, not `remove_path_family` per victim. That helper re-scans the
        // whole file map on every call to find a directory's children, which is
        // what a delete needs and this does not: every key here came *from* the
        // map, so each is already an exact path. Calling it in a loop would make
        // this O(withdrawn x indexed), and a committed `site-packages` tree
        // withdraws thousands of paths — with `slot.install` waiting behind it.
        let mut ids = Vec::new();
        for path in &withdrawn {
            if let Some(entry) = inner.files.remove(path) {
                ids.extend((0..entry.chunks).map(|i| chunk_id(path, i as usize)));
            }
        }
        inner.index.delete(&ids);
        inner.sparse.delete(&ids);
        inner.revision += 1;
        drop(inner);
        self.dirty.store(true, Ordering::Relaxed);
        true
    }

    /// Delete every indexed path absent from `files`. I/O-free (the file map
    /// already knows each path's chunk count), so this is cheap enough to run on
    /// any membership change.
    fn prune_to(&self, files: &[String]) -> bool {
        let present: HashSet<&str> = files.iter().map(String::as_str).collect();
        let _serialize = self.apply_mu.lock().unwrap_or_else(|e| e.into_inner());
        let mut inner = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let stale: Vec<String> = inner
            .files
            .keys()
            .filter(|p| !present.contains(p.as_str()))
            .cloned()
            .collect();
        if stale.is_empty() {
            return false;
        }
        for p in &stale {
            remove_path_family(&mut inner, p);
        }
        inner.revision += 1;
        drop(inner);
        self.dirty.store(true, Ordering::Relaxed);
        true
    }

    /// Compute the work for one file: read, hash, chunk, embed. Pure with
    /// respect to the index — it takes only a read lock to learn the known hash —
    /// so it is safe to run many of these at once.
    ///
    /// **Nothing that yields no chunks is read.** A path the chunker rejects by
    /// name never opens; a file over the scan cap or binary by the 8 KiB sniff
    /// is dropped by [`read_scannable`] before its body is pulled into memory.
    /// Reading them was never wrong, only wasteful — and it happened on every
    /// reconcile and every process start, because the freshness hash is computed
    /// from content the chunker then discards.
    ///
    /// `None` means "nothing to do" (content unchanged).
    fn plan_for(&self, path: &str) -> Option<PathPlan> {
        // The reason travels with the hash: an unread file's hash alone cannot
        // distinguish the category it was withdrawn for. See `unreadable_plan`.
        let known = {
            let inner = self.inner.read().unwrap_or_else(|e| e.into_inner());
            inner.files.get(path).map(|e| (e.hash, e.no_chunks))
        };
        let known_hash = known.map(|(hash, _)| hash);
        // Rejected on the name alone: no open, no read, no hash.
        if !self.chunker.admits(path) {
            return unreadable_plan(path, known, NoChunks_::Filtered);
        }
        let bytes = match read_scannable(&self.root.join(path)) {
            Err(_) => return Some(PathPlan::Remove(path.to_string())),
            Ok(ScanRead::Text(bytes)) => bytes,
            // Over the cap, or binary: `indexable_text` would reject these from
            // the bytes, so there is nothing to gain by reading them.
            Ok(ScanRead::Binary) => return unreadable_plan(path, known, NoChunks_::Binary),
            Ok(ScanRead::TooLarge) => {
                return unreadable_plan(path, known, NoChunks_::Oversized);
            }
        };
        let hash = content_hash(&bytes);
        if known_hash == Some(hash) {
            // The vectors are current. The lexical index may still not be — a
            // store from before hybrid, or one whose tokenizer version moved —
            // so chunk (cheap) without embedding (not cheap) and index the terms.
            if self.sparse_has(path, &hash) {
                return None; // both legs current → nothing to do
            }
            return match self.chunker.chunk(path, &bytes) {
                Some(chunks) if !chunks.is_empty() => Some(PathPlan::SparseOnly {
                    path: path.to_string(),
                    hash,
                    chunks,
                }),
                // A file the chunker now yields nothing for is already recorded
                // as such; there is no lexical work to do.
                _ => None,
            };
        }
        match self.chunker.chunk(path, &bytes) {
            // binary/oversized/non-UTF-8, or empty → no chunks
            None => Some(PathPlan::NoChunks {
                path: path.to_string(),
                hash,
                reason: NoChunks_::Empty,
            }),
            Some(chunks) if chunks.is_empty() => Some(PathPlan::NoChunks {
                path: path.to_string(),
                hash,
                reason: NoChunks_::Empty,
            }),
            Some(chunks) => {
                // Content-addressed cache lookup before the (expensive) embed. The
                // key is this file's content hash plus the chunker's output-key
                // (the resolved language), which together fix the chunk boundaries,
                // so cached vectors always line up with these chunks; `get`'s count
                // guard rejects any entry that would not. A hit skips embedding; a
                // miss embeds and writes through, so the next build over this
                // content — a fresh worktree, a re-load — reads it back in seconds.
                let output_key = self.chunker.output_key(path);
                let (vectors, from_cache) = match self
                    .cache
                    .as_ref()
                    .and_then(|c| c.get(&hash, output_key.as_ref(), chunks.len()))
                {
                    Some(cached) => (cached, true),
                    None => {
                        let texts: Vec<String> = chunks.iter().map(|c| c.text.clone()).collect();
                        // On an embed error, leave prior chunks intact (totality);
                        // a later apply or the warmer's reconcile retries this file.
                        let vectors = self.embedder.embed_documents(&texts).ok()?;
                        if let Some(c) = self.cache.as_ref() {
                            c.put(&hash, output_key.as_ref(), &vectors);
                        }
                        (vectors, false)
                    }
                };
                Some(PathPlan::Embed {
                    path: path.to_string(),
                    hash,
                    chunks,
                    vectors,
                    from_cache,
                })
            }
        }
    }

    /// Whether the lexical index already holds this file at this content hash.
    ///
    /// Asks about the first chunk only. A file's chunks share one content hash
    /// and are written as one family, so the first is present exactly when the
    /// family is — the same reasoning `rebuild_file_map` relies on.
    fn sparse_has(&self, path: &str, hash: &[u8; 32]) -> bool {
        let inner = self.inner.read().unwrap_or_else(|e| e.into_inner());
        match inner.files.get(path) {
            // Recorded as holding no chunks: there is nothing for the lexical
            // index to hold either, so it is as current as it can be.
            Some(entry) if entry.chunks == 0 => true,
            _ => inner.sparse.is_fresh(&chunk_id(path, 0), hash),
        }
    }

    /// [`plan_for`](Self::plan_for) with the panic contained to the file that
    /// caused it. **Every path into planning goes through this**, sequential and
    /// parallel alike, so the two cannot drift apart again.
    ///
    /// Letting a panic escape costs far more than the file, and the two paths
    /// fail *differently* — both silently, in opposite directions:
    ///
    /// - **Parallel:** the panic takes down a worker and discards every plan it
    ///   had already built. `join().unwrap_or_default()` then swallows it, so
    ///   `reconcile` returns normally and `bring_up` calls `mark_warm()`,
    ///   certifying an index that is quietly missing those files. Measured on a
    ///   13-file batch with one panicking file: 12 indexed, reported as success.
    /// - **Sequential:** the panic unwinds the whole batch. `reconcile` never
    ///   returns, `mark_warm()` never runs, and `SemanticWarmer` catches the
    ///   unwind at the top — so the tier never becomes ready and never says why.
    ///
    /// Neither repairs itself, because an unchanged file joins no later
    /// incremental apply.
    ///
    /// Contained, a panicking file costs exactly itself — the same as an embed
    /// error, which this code already treats as survivable.
    ///
    /// Only the parallel path had this, which is why issue #295 showed up as a
    /// macOS-only test failure: a hosted runner has three cores, `WorkerPool`
    /// reserves two for interactive work, and a background lease of one worker
    /// takes the sequential path.
    fn plan_for_contained(&self, path: &str) -> Option<PathPlan> {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.plan_for(path)))
            .ok()
            .flatten()
    }

    /// Compute the work for a set of paths. The caller holds `apply_mu`, so the
    /// snapshot this reads stays valid until the matching commit; the write lock
    /// is left free during the (slow) embedding so searches never block on it.
    ///
    /// **Files are planned in parallel.** Embedding dominates a cold build by
    /// orders of magnitude, and doing it one file at a time left a 32-core
    /// machine running at 2 cores while a 926-file repository took ~21 minutes.
    /// Nothing about the work is sequential: `plan_for` only takes a read lock to
    /// learn a hash, `Embedder` and `Chunker` are both `Send + Sync`, and the
    /// plan is reassembled in the caller's path order afterwards, so the commit
    /// sees exactly the sequence it saw before.
    ///
    /// Workers share a cursor rather than taking a slice each — files vary hugely
    /// in chunk count, so fixed slices would leave most workers idle behind the
    /// one that drew a large file. They draw the **largest file first**, so a
    /// batch's tail is made of its smallest files rather than of whatever the
    /// last draw happened to be; see [`draw_order`] for the measurement.
    #[cfg(test)]
    fn gather(&self, paths: &[String], work: scout_core::pool::Work) -> Vec<PathPlan> {
        self.gather_cancelled(paths, work, &|| false)
    }

    fn gather_cancelled(
        &self,
        paths: &[String],
        work: scout_core::pool::Work,
        cancel: &dyn Fn() -> bool,
    ) -> Vec<PathPlan> {
        // The build asks for one worker per file, so an unrestricted lease
        // empties the pool and starves every concurrent query to the sequential
        // floor (roadmap N4). Background work therefore stops at the reserve -
        // but work a caller is waiting on must not, or the reserve would be held
        // for nobody while the caller it exists to protect is the one throttled.
        let Some(lease) = self
            .pool
            .lease_until(paths.len().max(1), work, None, cancel)
        else {
            return Vec::new();
        };
        let workers = lease.workers().min(paths.len().max(1));
        if workers <= 1 || paths.len() < 2 {
            // `plan_for_contained`, not `plan_for`: this path is not the rare
            // one. A single-file watcher apply always lands here, and so does
            // *every* batch on a machine whose background share is one worker —
            // `WorkerPool` reserves `capacity.div_ceil(4).max(2)` for
            // interactive work, so a 3-core host leaves exactly that. Without
            // containment a panicking chunker takes down the whole batch there
            // while costing only its own file on a large machine.
            return paths
                .iter()
                .take_while(|_| !cancel())
                .filter_map(|p| self.plan_for_contained(p))
                .collect();
        }

        use std::sync::atomic::{AtomicUsize, Ordering};
        // After the sequential path above, so a one-file watcher apply never pays
        // the `metadata` sweep this costs.
        let order = draw_order(&self.root, self.chunker.as_ref(), paths);
        let next = AtomicUsize::new(0);
        let collected: Vec<Vec<(usize, PathPlan)>> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..workers)
                .map(|_| {
                    let next = &next;
                    let order = &order;
                    scope.spawn(move || {
                        let mut mine: Vec<(usize, PathPlan)> = Vec::new();
                        loop {
                            let drawn = next.fetch_add(1, Ordering::Relaxed);
                            let Some(&i) = order.get(drawn) else {
                                break;
                            };
                            if let Some(plan) = self.plan_for_contained(&paths[i]) {
                                mine.push((i, plan));
                            }
                        }
                        mine
                    })
                })
                .collect();
            handles
                .into_iter()
                // With per-file containment above, a worker can only fail to join
                // if the harness itself broke; keep its partial results rather
                // than discard them.
                .map(|h| h.join().unwrap_or_default())
                .collect()
        });

        // Back into the caller's order: the commit applies these in sequence and
        // a reordered plan would change which write wins for a repeated path.
        // Workers now draw in a different order from the caller's, so this sort
        // carries weight it did not before — it is what keeps the two apart.
        let mut ordered: Vec<(usize, PathPlan)> = collected.into_iter().flatten().collect();
        ordered.sort_by_key(|(i, _)| *i);
        ordered.into_iter().map(|(_, plan)| plan).collect()
    }

    /// Capture dense and sparse facts from one root revision, before global ranking.
    pub fn instance_identity(&self) -> u64 {
        self.instance
    }
    pub fn identity(&self) -> String {
        let inner = self.inner.read().unwrap_or_else(|error| error.into_inner());
        let sparse_ready = self.sparse_ready.load(Ordering::Acquire);
        format!("{}:{}:{sparse_ready}", self.instance, inner.revision)
    }

    pub fn query_snapshot(
        &self,
        query: &str,
        keeps: impl Fn(&str) -> bool,
    ) -> Result<SemanticQuerySnapshot, String> {
        self.query_snapshot_deadline(query, keeps, None)
    }

    pub fn query_snapshot_deadline(
        &self,
        query: &str,
        keeps: impl Fn(&str) -> bool,
        deadline: Option<Instant>,
    ) -> Result<SemanticQuerySnapshot, String> {
        self.query_snapshot_cancelled(query, keeps, deadline, &|| {
            deadline.is_some_and(|deadline| Instant::now() >= deadline)
        })
    }

    fn query_snapshot_cancelled(
        &self,
        query: &str,
        keeps: impl Fn(&str) -> bool,
        deadline: Option<Instant>,
        cancel: &dyn Fn() -> bool,
    ) -> Result<SemanticQuerySnapshot, String> {
        let check = || scout_retrieval::check_cancelled(cancel).map_err(|error| error.to_string());
        check()?;
        let _lease = self
            .pool
            .lease_until(1, scout_core::pool::Work::Interactive, deadline, cancel)
            .ok_or("The semantic find deadline expired while waiting for workers.")?;
        let vector = self
            .embedder
            .embed_query_cancelled(query, cancel)
            .map_err(|error| error.to_string())?;
        let inner = loop {
            check()?;
            match self.inner.try_read() {
                Ok(inner) => break inner,
                Err(std::sync::TryLockError::Poisoned(error)) => break error.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => {
                    std::thread::sleep(Duration::from_millis(1))
                }
            }
        };
        let dense = inner
            .index
            .query_snapshot_cancelled(&vector, |meta| keeps(&meta.path), cancel)
            .map_err(|error| error.to_string())?;
        let sparse_ready = self.sparse_ready.load(Ordering::Relaxed);
        let (sparse_stats, sparse) = if sparse_ready {
            inner
                .sparse
                .query_snapshot_cancelled(query, |meta| keeps(&meta.path), cancel)
                .map_err(|error| error.to_string())?
        } else {
            Default::default()
        };
        let mut entries = Vec::new();
        for entry in inner.index.entries() {
            check()?;
            if keeps(&entry.2.path) {
                entries.push(entry);
            }
        }
        sort_by_cancelled(&mut entries, |a, b| a.0.cmp(b.0), cancel)
            .map_err(|error| error.to_string())?;
        let mut bytes = self.vector_space.as_bytes().to_vec();
        bytes.push(u8::from(sparse_ready));
        for (id, hash, _) in entries {
            check()?;
            bytes.extend_from_slice(&(id.len() as u64).to_le_bytes());
            bytes.extend_from_slice(id.as_bytes());
            bytes.extend_from_slice(hash);
        }
        let owned_identity = content_hash_cancelled(&bytes, cancel)
            .map_err(|error| error.to_string())?
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        check()?;
        Ok(SemanticQuerySnapshot {
            engine_id: self.instance,
            owned_identity,
            identity: format!("{}:{}:{sparse_ready}", self.instance, inner.revision),
            vector_space: self.vector_space.clone(),
            dense,
            sparse_stats,
            sparse,
            sparse_ready,
        })
    }
    pub fn vector_space(&self) -> &str {
        &self.vector_space
    }

    /// Embed the query (the arctic instruction prefix is applied inside
    /// [`Embedder::embed_query`]) and return the top-`k` chunks by cosine. Never
    /// errors — a query-embed failure yields an empty, `partial` result
    /// (invariant 7: a missing/failing tier degrades, never errors).
    ///
    /// At most [`CHUNKS_PER_PATH`] of those come from any one file; see there.
    pub fn search(&self, query: &str, k: usize) -> SemanticOutcome {
        let _lease = self.pool.lease(1);
        let qv = match self.embedder.embed_query(query) {
            Ok(v) => v,
            Err(_) => {
                return SemanticOutcome {
                    matches: Vec::new(),
                    partial: true,
                    ranking_identity: None,
                };
            }
        };
        let inner = self.inner.read().unwrap_or_else(|e| e.into_inner());
        // Diversify the **whole** ranked list, then take `k`.
        //
        // Any horizon that depends on `k` breaks paging, and `tools.rs` pages by
        // passing `k = skip + take`. A larger `k` would let the cap promote a
        // path the smaller `k` never reached, reordering the prefix that page
        // one already returned — so a hit could arrive twice or not at all.
        // Ordering the entire list makes every page a prefix of one total order.
        //
        // It also removes the other failure a fixed window had: when one file
        // owned every hit inside it, the file ranking just past its edge was
        // never seen at all.
        //
        // The cost is a full sort where a top-`k` heap would do, against a scan
        // that already computes a dot product for every record — the scan
        // dominates, and adr-006 budgets it at a few milliseconds for 5k–50k
        // chunks.
        let dense = inner
            .index
            .search(&qv, inner.index.len())
            .unwrap_or_default();
        // Fuse before diversifying, so the cap still runs over one total order.
        let sparse_ready = self.sparse_ready.load(Ordering::Relaxed);
        let sparse = sparse_ready.then_some(&inner.sparse);
        let hits = fuse(dense, sparse, query);
        let matches = diversify(hits, k);
        SemanticOutcome {
            ranking_identity: Some(format!(
                "{}:{}:{sparse_ready}",
                self.instance, inner.revision
            )),
            partial: self.warming.load(Ordering::Relaxed),
            matches,
        }
    }

    /// What the last build actually did, for `server_status`.
    ///
    /// Everything found this session — lockfiles, translation bundles, a .NET
    /// manifest — was found by building an index and reading the results back
    /// through a hand-built harness. This is that, without the harness: an
    /// agent working in a repository can see which files were withdrawn and
    /// which ones cost the most, and `semantic.exclude` is the knob it can then
    /// turn. The two are only useful together.
    pub fn stats(&self, costliest: usize) -> SemanticStats {
        let inner = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let mut out = SemanticStats {
            chunks: inner.index.len(),
            lexical_chunks: inner.sparse.len(),
            embedded_files: 0,
            examined_files: inner.files.len(),
            withdrawn: Vec::new(),
            withdrawn_complete: self.examined_everything.load(Ordering::Relaxed),
            costliest: Vec::new(),
        };
        let mut counts: HashMap<&'static str, usize> = HashMap::new();
        let mut ranked: Vec<(&str, u32)> = Vec::new();
        for (path, entry) in &inner.files {
            match entry.no_chunks {
                Some(reason) => *counts.entry(reason.as_str()).or_insert(0) += 1,
                None if entry.chunks > 0 => {
                    out.embedded_files += 1;
                    ranked.push((path.as_str(), entry.chunks));
                }
                None => {}
            }
        }
        // Descending by chunk count, then by path so the report is stable
        // between two calls over an unchanged index.
        ranked.sort_unstable_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
        out.costliest = ranked
            .into_iter()
            .take(costliest)
            .map(|(p, c)| (p.to_string(), c))
            .collect();
        out.withdrawn = {
            let mut w: Vec<(String, usize)> = counts
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect();
            w.sort_unstable();
            w
        };
        out
    }

    /// Number of indexed chunks (used by the server for a scope-aware `k`).
    pub fn len(&self) -> usize {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .index
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Persist the store if there are unsaved changes. Non-panicking: an I/O
    /// error re-arms `dirty` so a later flush retries; a lost save just re-embeds
    /// stale files next startup (content-hash recoverable).
    pub fn flush_to_disk(&self) -> bool {
        if !self.dirty.swap(false, Ordering::Relaxed) {
            return false;
        }
        let inner = self.inner.read().unwrap_or_else(|e| e.into_inner());
        // The lexical index is saved first and its failure is not fatal: it can
        // always be rebuilt by re-chunking, whereas losing the vectors costs an
        // embed. A store whose `sparse.bin` is missing simply rebuilds it next
        // start, which is the same path every pre-hybrid store takes.
        //
        // **The two files are one generation, and either failing voids both.**
        // `files` is rebuilt from the vector store alone, so any pair of stores
        // written from different generations leaves lexical records the next
        // reconcile can neither see nor prune — they sit in the index skewing
        // document frequencies and average length for good.
        //
        // Both directions do it. A failed lexical save leaves an older
        // `sparse.bin` beside a newer `store.bin`, holding files since deleted.
        // A failed *vector* save leaves a newer `sparse.bin` beside an older
        // `store.bin`: a file added and then removed before the next start is
        // in neither the dense store nor the workspace, so nothing ever visits
        // it, and its terms stay forever.
        //
        // Deleting `sparse.bin` on either failure turns both into the rebuild
        // path, which costs a re-chunk and is already the safe outcome.
        //
        // **And an incomplete one is never written at all.** The warmer flushes
        // on a timer, and during a rebuild beside a complete dense store
        // `is_warming` is false — so a tick mid-rebuild would persist a
        // *partial* lexical index under a version that matches. The next start
        // would accept it, set `sparse_ready`, and fuse against a corpus missing
        // most of the workspace, permanently, because nothing would ever rebuild
        // it. This is the failure the dense side's warm marker exists for; here
        // the file is simply not written until the leg is complete, and the
        // delete below turns the interrupted case back into a rebuild.
        let sparse_saved = self.sparse_ready.load(Ordering::Relaxed)
            && inner.sparse.save(&self.vectors_dir).is_ok();
        // True once no `sparse.bin` is on disk. `NotFound` is the ordinary
        // answer — nothing was ever written — and counts as gone.
        let drop_sparse = || match std::fs::remove_file(self.vectors_dir.join("sparse.bin")) {
            Ok(()) => true,
            Err(e) => e.kind() == std::io::ErrorKind::NotFound,
        };
        if !sparse_saved && !drop_sparse() {
            // Neither writable nor removable, so a stale generation survives on
            // disk and `open` will take it: the version pins the chunker scheme
            // and the filter, not which generation wrote it. Re-arm instead of
            // reporting a clean flush, so the next one retries both files.
            self.dirty.store(true, Ordering::Relaxed);
        }
        match inner.index.save(&self.vectors_dir) {
            Ok(()) => {
                // Stamp completeness only *after* the store it describes is on
                // disk. A crash in between leaves the marker absent, so the next
                // start re-warms — the safe direction. The reverse order could
                // certify a store that was never written.
                if !self.is_warming() {
                    write_warm_marker(&self.vectors_dir, inner.index.version());
                }
                true
            }
            Err(_) => {
                // The vector store is a generation behind whatever was just
                // written beside it, so the lexical index cannot be trusted to
                // describe it.
                drop_sparse();
                self.dirty.store(true, Ordering::Relaxed);
                false
            }
        }
    }

    /// Wait out any in-flight apply, then persist. Called at idle eviction:
    /// the slot has already removed this engine, so no *new* apply can start;
    /// taking `apply_mu` blocks until an apply that began before the removal — a
    /// flusher's `apply_semantic`, mid-write on the store — finishes and releases
    /// it (that apply set `dirty` before releasing, so the flush below sees it). The
    /// store is then consistent on disk before the caller drops the last reference
    /// and a re-warm re-opens it. Distinct from [`flush_to_disk`](Self::flush_to_disk),
    /// which does not serialize against applies and is right on the warmer's own thread.
    pub fn quiesce_and_persist(&self) {
        let _serialize = self.apply_mu.lock().unwrap_or_else(|e| e.into_inner());
        // Under the same lock every apply takes: mark retired so a writer that took
        // a slot snapshot before this eviction and reaches `apply_reporting` after
        // this releases finds it retired and no-ops, instead of writing a detached
        // store and holding the model resident for the whole apply.
        self.retired.store(true, Ordering::Release);
        self.flush_to_disk();
    }

    /// The warmer calls this once its initial `reconcile` completes: from here the
    /// index covers the whole workspace, so `search` stops reporting `partial` and
    /// the next flush records that fact for the next process (see
    /// [`warm_marker_matches`]).
    pub fn mark_warm(&self) {
        self.warming.store(false, Ordering::Relaxed);
        // A warm that embedded nothing new (an already-current store) leaves
        // nothing to flush, so no later flush would stamp the marker. `!dirty`
        // means the on-disk store already equals this now-complete index, so it
        // can be certified right away; otherwise the flush above does it.
        if !self.dirty.load(Ordering::Relaxed) {
            let inner = self.inner.read().unwrap_or_else(|e| e.into_inner());
            write_warm_marker(&self.vectors_dir, inner.index.version());
        }
    }

    pub fn is_warming(&self) -> bool {
        self.warming.load(Ordering::Relaxed)
    }
}

/// Reciprocal-rank fusion's constant. 60 is the value the original paper
/// settled on and the field kept.
const RRF_K: f32 = 60.0;

/// Fuse the dense ranking with the lexical one.
///
/// **RRF, because the two scores are not comparable.** A cosine lives in
/// [-1, 1] and a BM25 score is unbounded; normalizing either into the other's
/// range would invent a relationship neither has. RRF reads only each leg's
/// *ordering*, so nothing needs normalizing and neither leg can dominate by
/// having larger numbers.
///
/// Measured across three corpora, this beats the dense leg alone on every
/// corpus's top-1 and on four probes of five — including the named failure, a
/// near-verbatim quotation the dense leg ranked 33rd and 168th when asked as a
/// question. It is not a universal win. The fifth probe is one the dense leg
/// already answered well and the lexical leg badly, and fusion landed on the
/// dense rank rather than improving it; and where a query shares no vocabulary
/// with its answer, the lexical leg has nothing to contribute and fusion cannot
/// invent understanding. See `semantic-performance.md`.
///
/// **The whole list is fused, never a window of it.** `search` hands its result
/// to [`diversify`], whose cap must run over one total order or paging breaks —
/// see the reasoning there. A fusion over the top-`k` only would make the order
/// depend on `k`, which is the same defect one layer down.
///
/// A document the lexical leg never reaches keeps only its dense contribution,
/// which is exactly right: it is ranked by the leg that has an opinion.
///
/// `sparse` is `None` while the lexical index is still being rebuilt beside a
/// complete dense one. The dense leg then ranks alone — but through this same
/// function, so `score` stays `1/(60 + rank)` and never becomes a cosine for
/// one window and a reciprocal rank for the rest of the time.
fn fuse<'a>(
    dense: Vec<(f32, &'a ChunkMeta)>,
    sparse: Option<&'a SparseIndex<ChunkMeta>>,
    query: &str,
) -> Vec<(f32, &'a ChunkMeta, bool)> {
    // Identity is (path, start_line): a chunk's own coordinates, stable across
    // both indexes without either needing to hand back an id.
    //
    // **Borrowed, not cloned.** Both legs already hand back `&ChunkMeta`, and
    // this runs once per chunk in the store on every query — cloning the path
    // here would allocate a String per chunk against a budget adr-006 sets at a
    // few milliseconds for 5k–50k chunks.
    let key = |m: &'a ChunkMeta| (m.path.as_str(), m.start_line);

    let lexical = sparse.map_or_else(Vec::new, |ix| ix.search(query, ix.len()));
    let mut rank_of: HashMap<(&'a str, usize), usize> = HashMap::with_capacity(lexical.len());
    for (position, (_, meta)) in lexical.iter().enumerate() {
        rank_of.insert(key(meta), position);
    }
    if rank_of.is_empty() {
        // No lexical opinion at all — the leg withheld while it rebuilds, an
        // empty index, or a query reaching no term. The dense order is kept
        // exactly as it was, but the scores are
        // still converted: every surface promises `score` is `1/(60+rank)`,
        // bounded and never a similarity, and returning raw cosines here would
        // make that true only for the fused route. A caller cannot see which
        // route ran before reading the number.
        return dense
            .into_iter()
            .enumerate()
            .map(|(rank, (_, meta))| (1.0 / (RRF_K + rank as f32), meta, false))
            .collect();
    }

    let mut fused: Vec<(f32, &ChunkMeta, bool)> = dense
        .into_iter()
        .enumerate()
        .map(|(dense_rank, (_, meta))| {
            let mut score = 1.0 / (RRF_K + dense_rank as f32);
            let lexical = rank_of.get(&key(meta));
            if let Some(&sparse_rank) = lexical {
                score += 1.0 / (RRF_K + sparse_rank as f32);
            }
            (score, meta, lexical.is_some())
        })
        .collect();
    // Ties break on the chunk's own coordinates, so two runs over one index
    // return one order and a page is always a prefix of it.
    fused.sort_by(|a, b| {
        b.0.total_cmp(&a.0)
            .then_with(|| a.1.path.cmp(&b.1.path))
            .then_with(|| a.1.start_line.cmp(&b.1.start_line))
    });
    fused
}

/// How many chunks of one file may take a place in a ranked result.
///
/// Adjacent chunks of a long document say almost the same thing, so they score
/// almost alike and arrive together. Measured on this repository, a question
/// answered in `AGENTS.md` spent two of its six places on the overlapping
/// windows `61-100` and `91-130`; on another, a question about the database
/// schema spent **four of five** on windows of one `.sql` file. Those places
/// cost the caller every other file it might have been shown.
///
/// Two is enough to say "and there is more here" without crowding the list.
const CHUNKS_PER_PATH: usize = 2;

/// Apply [`CHUNKS_PER_PATH`] to ranked hits, highest score first, and take `k`.
///
/// **This re-ranks; it never truncates.** Anything the cap holds back is kept
/// and appended in score order if the capped pass cannot fill `k`, so a query
/// whose answer genuinely lives in one file still gets every result it would
/// have got — just after the other files have had their turn.
///
/// The caller passes the *whole* ranked list, so the order this produces does
/// not depend on `k` and every page is a prefix of it. See
/// [`SemanticEngine::search`].
fn diversify(hits: Vec<(f32, &ChunkMeta, bool)>, k: usize) -> Vec<SemanticMatch> {
    let to_match = |(score, m, lexical): (f32, &ChunkMeta, bool)| SemanticMatch {
        path: m.path.clone(),
        start_line: m.start_line,
        end_line: m.end_line,
        preview: m.preview.clone(),
        score,
        lexical,
    };
    let mut seen: HashMap<&str, usize> = HashMap::new();
    let mut kept: Vec<SemanticMatch> = Vec::with_capacity(k.min(hits.len()));
    let mut held_back: Vec<SemanticMatch> = Vec::new();
    for hit in hits {
        let count = seen.entry(hit.1.path.as_str()).or_insert(0);
        if *count < CHUNKS_PER_PATH && kept.len() < k {
            *count += 1;
            kept.push(to_match(hit));
        } else if kept.len() + held_back.len() < k {
            held_back.push(to_match(hit));
        }
    }
    kept.extend(held_back.into_iter().take(k.saturating_sub(kept.len())));
    kept
}

/// The freshness key for a file that yields no chunks and was never read.
///
/// SHA-256 cannot produce it, so it can never collide with a real content hash:
/// a file that stops being binary hashes normally and is embedded.
///
/// Standing in for a content hash loses nothing that was not already lost. A
/// zero-chunk file holds no records in the index, so [`rebuild_file_map`] cannot
/// see it and drops its entry on every restart — the memo this key feeds was
/// always in-memory and always rebuilt.
const UNREAD_HASH: [u8; 32] = [0u8; 32];

/// The plan for a path that yields no chunks without being read: record it as
/// empty, or nothing at all when it is already recorded **for this same reason**.
///
/// The reason has to be compared, not only the sentinel hash. Every unread
/// category shares [`UNREAD_HASH`], so a file that moves between two of them —
/// a binary that grows past the size cap, a text file truncated to something
/// binary — matches on the hash alone and keeps the reason it no longer has.
/// `server_status.withdrawn` would then name the wrong category until a restart.
fn unreadable_plan(
    path: &str,
    known: Option<([u8; 32], Option<NoChunks_>)>,
    reason: NoChunks_,
) -> Option<PathPlan> {
    if known == Some((UNREAD_HASH, Some(reason))) {
        return None; // already known to produce nothing, for this reason
    }
    Some(PathPlan::NoChunks {
        path: path.to_string(),
        hash: UNREAD_HASH,
        reason,
    })
}

/// What one path will cost [`SemanticEngine::plan_for`], in bytes.
///
/// Every step of that function is linear in the file's size — the read, the
/// content hash, the chunker's scan, and the number of chunks the embedder then
/// sees — so the size predicts a cold embed and a warm hash-only skip alike.
///
/// Zero for anything that yields no chunks, because [`SemanticEngine::plan_for`]
/// now returns from each of these without reading the file: a path the chunker
/// rejects by name, a path that is gone (a cheap `Remove`), a directory, and a
/// file over [`MAX_SCAN_FILE_BYTES`]. Those must sort last. Costing a 24 MB
/// lockfile as the batch's most expensive job would spend the front of the
/// schedule on a file that is never embedded.
///
/// A binary file is the one case still costed by size, because no name predicts
/// it. That over-estimates a job now worth one open and 8 KiB, which is safe in
/// the direction that matters: over-estimating a cheap job only starts it early,
/// while under-estimating an expensive one is what leaves a batch draining on a
/// single worker.
fn plan_cost(root: &Path, chunker: &dyn Chunker, path: &str) -> u64 {
    if !chunker.admits(path) {
        return 0;
    }
    match std::fs::metadata(root.join(path)) {
        Ok(m) if m.is_file() && m.len() <= MAX_SCAN_FILE_BYTES => m.len(),
        _ => 0,
    }
}

/// The order [`SemanticEngine::gather`]'s workers draw `paths` in: the longest
/// job first.
///
/// `reconcile` hands `gather` an alphabetically sorted batch, so a draw order
/// taken from the caller's order has no relation to cost. Every worker then
/// waits at the commit for whichever one drew the largest file last. Measured on
/// this repository (929 files, 24 workers, 384 files per batch): the build holds
/// a steady 17.9 cores and collapses once per batch, to 2.8, to 6.9, and to 0.2,
/// which is 1,458 core-seconds — 81 s of a 342 s build.
///
/// Longest-processing-time-first is the classic answer, and its guarantee is
/// Graham's: `LPT ≤ (4/3 − 1/(3m)) · OPT`, so at `m = 24` a batch finishes
/// within 32% of the best schedule that exists. **`max(Σp/m, p_max)` is not
/// that guarantee** — it is the lower bound every schedule obeys, and no order
/// is promised to reach it.
///
/// The lower bound is still the useful half, because it bounds from below what
/// *no* ordering can beat. When one file's cost exceeds `Σp/m`, the batch cannot
/// finish before that single file does, whatever order the workers draw in:
/// `plan_for` embeds a file's chunks serially inside one worker, so a file is
/// indivisible. Batch 3 of this repository is that case at 2.50×, and it is why
/// the final drain survives this change.
///
/// Ties keep the caller's order, so a batch plans the same way twice. One
/// `metadata` call per path buys all of it, against ~0.4 CPU-seconds per chunk
/// of embedding.
fn draw_order(root: &Path, chunker: &dyn Chunker, paths: &[String]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..paths.len()).collect();
    let costs: Vec<u64> = paths.iter().map(|p| plan_cost(root, chunker, p)).collect();
    order.sort_unstable_by_key(|&i| (std::cmp::Reverse(costs[i]), i));
    order
}

/// Sits beside `store.bin` and records that the store next to it was built by a
/// warm that ran to completion. Holds the store version it certifies, so it can
/// never vouch for a store rebuilt under a different model or chunker.
const WARM_MARKER_FILE: &str = "warm-complete";

/// Whether the persisted store was proven to cover the workspace. Absent,
/// unreadable, or stamped for another version ⇒ no, and the caller re-warms.
fn warm_marker_matches(vectors_dir: &Path, version: &str) -> bool {
    std::fs::read_to_string(vectors_dir.join(WARM_MARKER_FILE))
        .is_ok_and(|stamped| stamped.trim() == version)
}

/// Best-effort: losing the marker only costs a re-warm next start, so an I/O
/// failure here must never disturb indexing.
fn write_warm_marker(vectors_dir: &Path, version: &str) {
    let _ = std::fs::create_dir_all(vectors_dir);
    let _ = std::fs::write(vectors_dir.join(WARM_MARKER_FILE), version);
}

fn commit(inner: &mut Inner, item: PathPlan) {
    match item {
        PathPlan::Remove(path) => remove_path_family(inner, &path),
        PathPlan::NoChunks { path, hash, reason } => {
            let old = inner.files.get(&path).map(|e| e.chunks).unwrap_or(0);
            if old > 0 {
                let ids: Vec<String> = (0..old).map(|i| chunk_id(&path, i as usize)).collect();
                inner.index.delete(&ids);
                inner.sparse.delete(&ids);
            }
            inner.files.insert(
                path,
                FileEntry {
                    hash,
                    chunks: 0,
                    no_chunks: Some(reason),
                },
            );
        }
        PathPlan::SparseOnly { path, hash, chunks } => {
            for (i, chunk) in chunks.iter().enumerate() {
                let meta = ChunkMeta {
                    path: path.clone(),
                    start_line: chunk.start_line,
                    end_line: chunk.end_line,
                    preview: snippet(&chunk.text),
                };
                inner
                    .sparse
                    .upsert(chunk_id(&path, i), &chunk.text, hash, meta);
            }
            // `files` is not touched: the vector index and the file map already
            // agree about this path, and only the lexical leg was behind.
        }
        PathPlan::Embed {
            path,
            hash,
            chunks,
            vectors,
            // Committed identically whether embedded fresh or read from cache — the
            // store record is the same; the distinction only shaped the report.
            from_cache: _,
        } => {
            let new_n = chunks.len() as u32;
            let old_n = inner.files.get(&path).map(|e| e.chunks).unwrap_or(0);
            for (i, (chunk, vec)) in chunks.iter().zip(&vectors).enumerate() {
                let meta = ChunkMeta {
                    path: path.clone(),
                    start_line: chunk.start_line,
                    end_line: chunk.end_line,
                    preview: snippet(&chunk.text),
                };
                // upsert only fails on a dim mismatch; swallow it so a single bad
                // vector never aborts the batch (totality) — it just isn't stored.
                let _ = inner
                    .index
                    .upsert(chunk_id(&path, i), vec, hash, meta.clone());
                // The lexical leg indexes the chunk's **whole text**, not the
                // stored preview: the preview is truncated for display, and
                // indexing it would silently drop the tail of every chunk.
                inner
                    .sparse
                    .upsert(chunk_id(&path, i), &chunk.text, hash, meta);
            }
            if old_n > new_n {
                let ids: Vec<String> = (new_n..old_n)
                    .map(|i| chunk_id(&path, i as usize))
                    .collect();
                inner.index.delete(&ids);
                inner.sparse.delete(&ids);
            }
            inner.files.insert(
                path,
                FileEntry {
                    hash,
                    chunks: new_n,
                    no_chunks: None,
                },
            );
        }
    }
}

/// Delete a path's chunk family and, if `path` names a directory that was
/// deleted/renamed, every indexed file beneath it — the watcher may report only
/// the directory path on a subtree change (mirrors the lexical engine).
fn remove_path_family(inner: &mut Inner, path: &str) {
    let prefix = format!("{path}/");
    let victims: Vec<String> = inner
        .files
        .keys()
        .filter(|p| p.as_str() == path || p.starts_with(&prefix))
        .cloned()
        .collect();
    if victims.is_empty() {
        return;
    }
    let mut ids = Vec::new();
    for p in &victims {
        if let Some(e) = inner.files.remove(p) {
            ids.extend((0..e.chunks).map(|i| chunk_id(p, i as usize)));
        }
    }
    inner.index.delete(&ids);
    inner.sparse.delete(&ids);
}

/// The shared per-user embedding-cache root, `~/.glidermcp/embed-cache/` (the
/// per-namespace subdirectory is appended in `assemble`). `None` when the cache
/// is disabled (`embed_cache_cap_bytes == 0`) or no home directory resolves — the
/// engine then runs without a cache, which is a slower build, never an error.
///
/// Beside the model cache deliberately: both are content-shared across every
/// workspace, so both survive `unload` and a self-hosted CI runner keeps them
/// across jobs — which is exactly what makes a worktree's semantic build cheap.
pub fn resolve_cache_dir(cfg: &SemanticConfig) -> Option<PathBuf> {
    if cfg.embed_cache_cap_bytes == 0 {
        return None;
    }
    dirs::home_dir().map(|h| h.join(".glidermcp").join("embed-cache"))
}

/// Verify weights, tokenizer, and configuration before sharing an embedding space.
/// Include the full fingerprint in persistent vector and shared cache versions.
fn model_fingerprint(model_dir: &Path) -> String {
    let mut identity = CandleEmbedder::identity_options().into_bytes();
    for name in ["model.safetensors", "config.json", "tokenizer.json"] {
        let Ok(bytes) = std::fs::read(model_dir.join(name)) else {
            return String::new();
        };
        identity.extend_from_slice(name.as_bytes());
        identity.extend_from_slice(&content_hash(&bytes));
    }
    content_hash(&identity)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Reconstruct the per-file map from the persisted store (the single source of
/// truth). Files with zero chunks (empty/binary) hold no records, so they are
/// absent here and simply re-read once after a restart — cheap, no re-embed.
fn rebuild_file_map(index: &FlatIndex<ChunkMeta>) -> HashMap<String, FileEntry> {
    let mut m: HashMap<String, FileEntry> = HashMap::new();
    for (id, hash, _meta) in index.entries() {
        if let Some((path, idx)) = parse_chunk_id(id) {
            let e = m.entry(path.to_string()).or_insert(FileEntry {
                hash: *hash,
                chunks: 0,
                no_chunks: None,
            });
            // The whole family shares the file hash; chunk count = max index + 1.
            e.chunks = e.chunks.max(idx + 1);
        }
    }
    m
}

#[cfg(test)]
mod tests {
    use super::*;
    use scout_retrieval::{Error, FakeEmbedder, LineWindowChunker};
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;

    const DIM: usize = 64;

    fn chunker() -> Box<dyn Chunker> {
        Box::new(LineWindowChunker::new(40, 10))
    }

    #[test]
    fn shared_registry_reuses_cpu_and_keeps_requested_fallback_notes() {
        for metal_first in [false, true] {
            let mut registry = HashMap::new();
            let cpu = || Ok((FakeEmbedder::new(DIM), DeviceKind::Cpu, None));
            let metal = || {
                Ok((
                    FakeEmbedder::new(DIM),
                    DeviceKind::Cpu,
                    Some("Metal unavailable".into()),
                ))
            };
            let (first, first_note) = acquire_model(
                &mut registry,
                "artifacts",
                if metal_first { "metal" } else { "cpu" },
                if metal_first { metal } else { cpu },
            )
            .unwrap();
            let (second, second_note) = acquire_model(
                &mut registry,
                "artifacts",
                if metal_first { "cpu" } else { "metal" },
                if metal_first { cpu } else { metal },
            )
            .unwrap();
            assert!(Arc::ptr_eq(&first, &second));
            assert_eq!(first_note.is_some(), metal_first);
            assert_eq!(second_note.is_some(), !metal_first);
            let (again, note) = acquire_model(&mut registry, "artifacts", "cpu", || {
                panic!("Auto and CPU use the same registry key")
            })
            .unwrap();
            assert!(Arc::ptr_eq(&again, &first));
            assert!(note.is_none());
            let weak = Arc::downgrade(&first);
            drop(first);
            drop(second);
            drop(again);
            assert!(weak.upgrade().is_none());
            let (fresh, _) = acquire_model(&mut registry, "artifacts", "cpu", cpu).unwrap();
            assert_eq!(registry.len(), 1);
            drop(fresh);
        }
    }
    #[test]
    fn artifact_identity_isolates_tokenizer_config_cache_and_legacy_stores() {
        let models = tempfile::tempdir().unwrap();
        for name in ["model.safetensors", "config.json", "tokenizer.json"] {
            std::fs::write(models.path().join(name), name).unwrap();
        }
        let first = model_fingerprint(models.path());
        assert_eq!(first.len(), 64);
        std::fs::write(models.path().join("tokenizer.json"), "changed tokenizer").unwrap();
        let tokenizer = model_fingerprint(models.path());
        assert_ne!(first, tokenizer);
        std::fs::write(models.path().join("config.json"), "changed configuration").unwrap();
        let config = model_fingerprint(models.path());
        assert_ne!(tokenizer, config);
        assert_ne!(
            cache::namespace("same", &first, DIM, "line", "s40o10"),
            cache::namespace("same", &tokenizer, DIM, "line", "s40o10")
        );
        let root = tempfile::tempdir().unwrap();
        let store = root.path().join(".vectors");
        std::fs::write(root.path().join("a.rs"), "fn needle() {}\n").unwrap();
        let legacy = SemanticEngine::with_embedder(
            root.path(),
            &store,
            Box::new(FakeEmbedder::new(DIM)),
            chunker(),
            "same",
        );
        legacy.reconcile(
            &["a.rs".into()],
            &|| false,
            scout_core::pool::Work::Interactive,
        );
        legacy.mark_warm();
        legacy.flush_to_disk();
        drop(legacy);
        let build = |fingerprint: &str| {
            SemanticEngine::assemble(
                root.path(),
                &store,
                Box::new(FakeEmbedder::new(DIM)),
                chunker(),
                "same",
                fingerprint,
                scout_core::pool::WorkerPool::new(2),
                (DeviceKind::Cpu, None),
                None,
                0,
            )
        };
        let identified = build(&first);
        assert!(identified.is_warming());
        assert_eq!(identified.len(), 0);
        identified.reconcile(
            &["a.rs".into()],
            &|| false,
            scout_core::pool::Work::Interactive,
        );
        identified.mark_warm();
        identified.flush_to_disk();
        let space = identified.vector_space().to_string();
        drop(identified);
        let reused = build(&first);
        assert!(!reused.is_warming());
        assert_eq!(reused.len(), 1);
        assert_eq!(reused.vector_space(), space);
        drop(reused);
        let changed = build(&tokenizer);
        assert_ne!(changed.vector_space(), space);
        assert!(changed.is_warming());
        assert_eq!(changed.len(), 0);
    }

    #[test]
    fn snapshot_cancellation_stops_dense_sparse_and_identity_passes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "a.rs", "fn needle() {}\n");
        write(root, "b.rs", "fn needle_two() {}\n");
        let e = engine(root);
        e.reconcile(
            &["a.rs".into(), "b.rs".into()],
            &|| false,
            scout_core::pool::Work::Interactive,
        );
        e.mark_warm();
        assert_eq!(e.query_snapshot("needle", |_| true).unwrap().dense.len(), 2);
        for stop_after in [1, 3, 5] {
            let visited = std::cell::Cell::new(0);
            let result = e.query_snapshot_cancelled(
                "needle",
                |_| {
                    visited.set(visited.get() + 1);
                    true
                },
                None,
                &|| visited.get() >= stop_after,
            );
            assert!(
                result.is_err(),
                "a cancelled pass must not publish a snapshot"
            );
            assert_eq!(
                visited.get(),
                stop_after,
                "stop during the intended corpus pass"
            );
        }
        assert!(
            e.query_snapshot_deadline(
                "needle",
                |_| true,
                Some(Instant::now() - Duration::from_millis(1))
            )
            .is_err()
        );
    }
    #[test]
    fn cancellation_after_an_indivisible_query_embed_rejects_the_result() {
        struct CancellingEmbedder {
            fake: FakeEmbedder,
            cancel: Arc<AtomicBool>,
        }
        impl Embedder for CancellingEmbedder {
            fn dim(&self) -> usize {
                self.fake.dim()
            }
            fn embed_documents(&self, texts: &[String]) -> scout_retrieval::Result<Vec<Vec<f32>>> {
                self.fake.embed_documents(texts)
            }
            fn embed_query(&self, query: &str) -> scout_retrieval::Result<Vec<f32>> {
                let vector = self.fake.embed_query(query)?;
                self.cancel.store(true, Ordering::Relaxed);
                Ok(vector)
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let e = SemanticEngine::with_embedder(
            dir.path(),
            &dir.path().join(".vectors"),
            Box::new(CancellingEmbedder {
                fake: FakeEmbedder::new(DIM),
                cancel: cancel.clone(),
            }),
            chunker(),
            "fake",
        );
        let visited = std::cell::Cell::new(0);
        let result = e.query_snapshot_cancelled(
            "needle",
            |_| {
                visited.set(visited.get() + 1);
                true
            },
            None,
            &|| cancel.load(Ordering::Relaxed),
        );
        assert!(result.is_err());
        assert_eq!(
            visited.get(),
            0,
            "the expired embedding must not reach any corpus scan"
        );
    }
    #[test]
    fn ranking_identity_tracks_index_updates_fusion_and_engine_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "a.rs", "fn needle() {}\n");
        write(root, "b.rs", "fn other() {}\n");
        let e = engine(root);
        let files = vec!["a.rs".to_string(), "b.rs".to_string()];
        e.reconcile(&files, &|| false, scout_core::pool::Work::Interactive);
        e.mark_warm();
        let identity = || e.search("needle", 1).ranking_identity.unwrap();
        let first = identity();
        assert_eq!(first, e.search("needle", 2).ranking_identity.unwrap());
        write(root, "a.rs", "fn changed() {}\n");
        e.apply(&["a.rs".to_string()], scout_core::pool::Work::Interactive);
        let edited = identity();
        assert_ne!(first, edited);
        e.sparse_ready.store(false, Ordering::Relaxed);
        let dense = identity();
        assert_ne!(edited, dense);
        e.sparse_ready.store(true, Ordering::Relaxed);
        assert_eq!(edited, identity());
        e.prune_to(&["a.rs".to_string()]);
        assert_ne!(edited, identity());
        let replacement = engine(root);
        assert_ne!(
            identity(),
            replacement.search("needle", 1).ranking_identity.unwrap()
        );
    }

    /// An engine over a workspace tempdir, indexing into a sibling vectors dir.
    fn engine(root: &Path) -> SemanticEngine {
        engine_at(root, &root.join(".vectors"))
    }

    /// Same, with the vectors dir named explicitly — for tests that reopen the
    /// same store across engine lifetimes.
    fn engine_at(root: &Path, vectors: &Path) -> SemanticEngine {
        SemanticEngine::with_embedder(
            root,
            vectors,
            Box::new(FakeEmbedder::new(DIM)),
            chunker(),
            "fake",
        )
    }

    /// Serializes every test that silences the panic hook, so two of them cannot
    /// interleave.
    ///
    /// `set_hook` is process-wide and the test harness runs a binary's tests
    /// concurrently. Two unsynchronized swaps race: each `take_hook` can pick up
    /// what the other just installed, and the later restore then leaves a
    /// **no-op hook installed for the rest of the run** — every later failure in
    /// the binary loses its panic message, which is the diagnostic someone needs
    /// exactly when a test starts failing.
    static PANIC_HOOK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Run `body` with panic output silenced, holding [`PANIC_HOOK`] throughout,
    /// and report whether it unwound.
    ///
    /// The `catch_unwind` is what makes restoring the hook unconditional: a body
    /// that unwound past this would leave the no-op hook installed and poison the
    /// mutex, turning one failing test into a silent binary.
    fn without_panic_output<T>(body: impl FnOnce() -> T) -> std::thread::Result<T> {
        let _serialize = PANIC_HOOK.lock().unwrap_or_else(|e| e.into_inner());
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(body));
        std::panic::set_hook(previous);
        outcome
    }

    fn write(root: &Path, rel: &str, body: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    }

    /// Adding a name to the built-in low-signal list must **not** require a
    /// chunker-version bump: a bump discards every store in the world and
    /// re-embeds every repository in order to delete a handful of files.
    ///
    /// That is safe only because of an ordering inside `plan_for` that nothing
    /// else asserts. It asks `admits` *before* it reads and hashes, so a path
    /// the chunker now rejects reaches `unreadable_plan` and yields a `NoChunks`
    /// plan whenever the store still holds real chunks for it. Reorder those two
    /// steps — hash first, return early on a match — and a withdrawn file keeps
    /// serving its chunks forever with no symptom anyone would notice, which is
    /// exactly the state the `decl-v4` bump once existed to escape.
    ///
    /// The store here is built, flushed, and reopened with the **same** scheme
    /// and filter id, so the reuse is real rather than an accident of a fresh
    /// index.
    /// The pre-publication sweep removes a whole withdrawn tree in one pass, and
    /// leaves everything still admitted exactly as it was.
    ///
    /// Many victims rather than one on purpose: the loop used to call
    /// `remove_path_family` per path, which re-scans the entire file map each
    /// time. A committed `site-packages` tree withdraws thousands of paths, and
    /// `slot.install` waits behind this.
    #[test]
    fn the_prepublication_sweep_clears_a_whole_withdrawn_tree() {
        struct DenyPrefix {
            inner: LineWindowChunker,
            deny: &'static str,
        }
        impl Chunker for DenyPrefix {
            fn chunk(&self, path: &str, bytes: &[u8]) -> Option<Vec<Chunk>> {
                if path.starts_with(self.deny) {
                    return None;
                }
                self.inner.chunk(path, bytes)
            }
            fn scheme(&self) -> &'static str {
                self.inner.scheme()
            }
            fn admits(&self, path: &str) -> bool {
                !path.starts_with(self.deny) && self.inner.admits(path)
            }
            fn filter_id(&self) -> String {
                self.inner.filter_id()
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let vectors = root.join(".vectors");
        let mut files = Vec::new();
        for i in 0..40 {
            write(
                root,
                &format!("deps/pkg{i}.dist-info/METADATA"),
                "Name: pkg
",
            );
            files.push(format!("deps/pkg{i}.dist-info/METADATA"));
        }
        for i in 0..10 {
            write(
                root,
                &format!("src/m{i}.md"),
                "the freshness gate drains
",
            );
            files.push(format!("src/m{i}.md"));
        }
        files.sort();
        {
            let e = engine_at(root, &vectors);
            e.reconcile(&files, &|| false, scout_core::pool::Work::Background);
            e.mark_warm();
            e.flush_to_disk();
            assert_eq!(e.len(), 50, "every file holds a chunk to begin with");
        }

        let e = SemanticEngine::with_embedder(
            root,
            &vectors,
            Box::new(FakeEmbedder::new(DIM)),
            Box::new(DenyPrefix {
                inner: LineWindowChunker::new(40, 10),
                deny: "deps/",
            }),
            "fake",
        );
        assert!(e.prune_withdrawn());
        assert_eq!(e.len(), 10, "the whole withdrawn tree is gone in one pass");
        assert!(
            !e.prune_withdrawn(),
            "and a second sweep finds nothing to do"
        );
        // The survivors are still reachable, so the sweep did not over-reach.
        assert!(
            e.search("freshness gate drains", 5)
                .matches
                .iter()
                .all(|m| m.path.starts_with("src/")),
            "only admitted files answer"
        );
    }

    /// The reconcile prunes a newly-withdrawn file, but it runs *after* the tier
    /// is published, and a warm store publishes as `Ready` at once. So without a
    /// prune before publication the first start after such a release answers
    /// queries from the payloads it is in the middle of withdrawing.
    ///
    /// This asserts the state at the moment of publication, which is the moment
    /// the reconcile has not reached yet.
    #[test]
    fn withdrawn_paths_are_gone_before_the_tier_is_published() {
        struct Withdraws {
            inner: LineWindowChunker,
            deny: &'static str,
        }
        impl Chunker for Withdraws {
            fn chunk(&self, path: &str, bytes: &[u8]) -> Option<Vec<Chunk>> {
                if path == self.deny {
                    return None;
                }
                self.inner.chunk(path, bytes)
            }
            fn scheme(&self) -> &'static str {
                self.inner.scheme()
            }
            fn admits(&self, path: &str) -> bool {
                path != self.deny && self.inner.admits(path)
            }
            fn filter_id(&self) -> String {
                self.inner.filter_id()
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let vectors = root.join(".vectors");
        write(
            root,
            "keep.md",
            "the freshness gate drains before it answers
",
        );
        write(
            root,
            "bundle.cjs",
            "webpack bundled output lives here
",
        );
        let files = vec!["bundle.cjs".to_string(), "keep.md".to_string()];
        {
            let e = engine_at(root, &vectors);
            e.reconcile(&files, &|| false, scout_core::pool::Work::Background);
            e.mark_warm();
            e.flush_to_disk();
        }

        let e = SemanticEngine::with_embedder(
            root,
            &vectors,
            Box::new(FakeEmbedder::new(DIM)),
            Box::new(Withdraws {
                inner: LineWindowChunker::new(40, 10),
                deny: "bundle.cjs",
            }),
            "fake",
        );
        // The store reopened warm, so `SemanticSlot::install` would publish it as
        // Ready right here — before any reconcile has run.
        assert!(!e.is_warming(), "a warm store publishes as Ready at once");
        assert_eq!(e.len(), 2, "and it still holds the withdrawn file's chunks");

        assert!(e.prune_withdrawn(), "the pre-publish sweep removes them");
        assert_eq!(e.len(), 1);
        assert!(
            !e.search("webpack bundled output", 5)
                .matches
                .iter()
                .any(|m| m.path == "bundle.cjs"),
            "so nothing can be served from a withdrawn path, even before the              reconcile reaches its batch"
        );
        // Idempotent, and it never touches a file that is still admitted.
        assert!(!e.prune_withdrawn(), "nothing left to withdraw");
        assert_eq!(e.len(), 1);
    }

    #[test]
    fn withdrawal_prunes_an_existing_store_without_a_version_bump() {
        struct Withdraws {
            inner: LineWindowChunker,
            deny: &'static str,
        }
        impl Chunker for Withdraws {
            fn chunk(&self, path: &str, bytes: &[u8]) -> Option<Vec<Chunk>> {
                if path == self.deny {
                    return None;
                }
                self.inner.chunk(path, bytes)
            }
            fn scheme(&self) -> &'static str {
                self.inner.scheme()
            }
            fn admits(&self, path: &str) -> bool {
                path != self.deny && self.inner.admits(path)
            }
            fn filter_id(&self) -> String {
                self.inner.filter_id()
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let vectors = root.join(".vectors");
        write(
            root,
            "keep.md",
            "the freshness gate drains before it answers
",
        );
        write(
            root,
            "bundle.cjs",
            "webpack bundled output lives here
",
        );
        let files = vec!["bundle.cjs".to_string(), "keep.md".to_string()];

        // A store from a released scout: both files admitted, warm, on disk.
        {
            let e = engine_at(root, &vectors);
            e.reconcile(&files, &|| false, scout_core::pool::Work::Background);
            e.mark_warm();
            e.flush_to_disk();
            assert_eq!(e.len(), 2, "both files hold chunks to begin with");
        }

        // The next release adds `bundle.cjs` to the built-in list. Same scheme,
        // same filter id — no version moved.
        let e = SemanticEngine::with_embedder(
            root,
            &vectors,
            Box::new(FakeEmbedder::new(DIM)),
            Box::new(Withdraws {
                inner: LineWindowChunker::new(40, 10),
                deny: "bundle.cjs",
            }),
            "fake",
        );
        assert!(
            !e.is_empty(),
            "the store was reused, not silently discarded — without this the              test would prove nothing about pruning"
        );
        assert!(
            !e.started_empty(),
            "and reused as a warm store, which is the case that matters"
        );

        e.reconcile(&files, &|| false, scout_core::pool::Work::Background);

        assert_eq!(e.len(), 1, "the withdrawn file's chunks are gone");
        assert!(
            !e.search("webpack bundled output", 5)
                .matches
                .iter()
                .any(|m| m.path == "bundle.cjs"),
            "and it is no longer reachable by a prose query"
        );
        assert!(
            e.search("freshness gate drains", 5)
                .matches
                .iter()
                .any(|m| m.path == "keep.md"),
            "while the file beside it is untouched"
        );
    }

    #[test]
    fn reconcile_populates_the_build_progress_counters() {
        // The reader math (percent/eta) is unit-tested in the server; this pins the
        // other half — that reconcile actually feeds the byte counters progress()
        // reads, so a real warming build reports non-zero progress rather than a
        // frozen zero. A fresh engine starts blank.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "a.rs", "fn one() {}\n");
        write(root, "b.rs", "fn two() {}\n");
        let e = engine(root);
        let before = e.progress();
        assert_eq!(before.total_bytes, 0, "nothing measured before a reconcile");
        assert!(before.elapsed.is_none());

        let files = vec!["a.rs".to_string(), "b.rs".to_string()];
        e.reconcile(&files, &|| false, scout_core::pool::Work::Background);

        let after = e.progress();
        assert!(
            after.total_bytes > 0,
            "the workspace was measured: {after:?}"
        );
        assert_eq!(
            after.processed_bytes, after.total_bytes,
            "a run that finished examined every byte it set out to: {after:?}"
        );
        assert!(
            after.elapsed.is_some(),
            "the build clock started: {after:?}"
        );
    }

    #[test]
    fn quiesce_and_persist_writes_the_store_so_a_reopen_recovers_it() {
        // Idle eviction persists through this before dropping the engine, so
        // the re-warm that re-opens the store finds it complete rather than stale.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "a.rs", "fn one() {}\n");
        let vectors = root.join(".vectors");
        {
            let e = engine_at(root, &vectors);
            e.reconcile(
                &["a.rs".to_string()],
                &|| false,
                scout_core::pool::Work::Background,
            );
            e.mark_warm();
            e.quiesce_and_persist();
            assert!(
                !e.flush_to_disk(),
                "quiesce_and_persist already wrote everything — nothing left dirty"
            );
        }
        // A fresh engine over the same store opens it, embed-free, with the vectors.
        let reopened = engine_at(root, &vectors);
        assert_eq!(reopened.len(), 1, "the persisted chunk survived the reopen");
        assert!(
            !reopened.started_empty(),
            "the reopen loaded a populated store, not a cold one"
        );
    }

    #[test]
    fn a_retired_engine_no_ops_a_late_apply() {
        // #533: after idle eviction hands the store off (`quiesce_and_persist`), a
        // writer that snapshotted this engine before eviction must not still write
        // it — its update would be lost and would pin the model for the whole apply.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "a.rs", "fn one() {}\n");
        let e = engine(root);
        e.reconcile(
            &["a.rs".to_string()],
            &|| false,
            scout_core::pool::Work::Background,
        );
        assert_eq!(e.len(), 1);

        e.quiesce_and_persist(); // eviction retires the engine

        write(root, "b.rs", "fn two() {}\n");
        let changed = e.apply(&["b.rs".to_string()], scout_core::pool::Work::Background);
        assert!(!changed, "a retired engine reports no change");
        assert_eq!(e.len(), 1, "and embeds nothing — the late write is a no-op");
    }

    #[test]
    fn a_second_concurrent_reconcile_leaves_the_progress_counters_alone() {
        // Two reconciles on one engine — a `sync {full}` during the warm — must not
        // both drive the counters, or their combined progress overshoots or stalls.
        // Holding the lock stands in for the owning reconcile; the second still
        // applies its files but touches none of the shared progress state.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "a.rs", "fn one() {}\n");
        let e = engine(root);
        let owner = e.progress_lock.lock().unwrap();

        let files = vec!["a.rs".to_string()];
        let report = e.reconcile(&files, &|| false, scout_core::pool::Work::Background);
        assert!(
            report.embedded_files >= 1,
            "the losing reconcile still applied"
        );

        let p = e.progress();
        assert_eq!(p.total_bytes, 0, "it did not stamp the denominator");
        assert_eq!(p.processed_bytes, 0, "it did not advance the numerator");
        assert!(p.elapsed.is_none(), "it did not start the owner's clock");
        drop(owner);
    }

    #[test]
    fn reconcile_then_search_ranks_the_matching_file_first() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // Each file is short (< chunk_size) → exactly one chunk whose text is the
        // whole file, so querying a file's content is an exact-vector match.
        write(
            root,
            "a.rs",
            "fn handle_request(req: Request) -> Response {}\n",
        );
        write(root, "b.rs", "fn hash_password(pw: &str) -> Hash {}\n");
        write(root, "c.rs", "struct Config { timeout: u32 }\n");
        let e = engine(root);
        let files = vec!["a.rs".to_string(), "b.rs".to_string(), "c.rs".to_string()];
        let report = e.reconcile(&files, &|| false, scout_core::pool::Work::Background);
        assert!(report.changed);
        assert_eq!(report.embedded_files, 3, "all three were embedded");
        assert_eq!(e.len(), 3, "one chunk per short file");

        let out = e.search("fn handle_request(req: Request) -> Response {}\n", 3);
        assert_eq!(out.matches[0].path, "a.rs", "exact content ranks first");
        // Ranking, not an absolute score: int8 quantization of a many-component
        // vector loses some magnitude, so an exact match's self-cosine is < 1 —
        // what must hold is that it outranks the unrelated files.
        assert!(
            out.matches.len() >= 2 && out.matches[0].score > out.matches[1].score,
            "exact match outranks the rest: {:?}",
            out.matches
                .iter()
                .map(|m| (m.path.as_str(), m.score))
                .collect::<Vec<_>>()
        );
        assert!(out.partial, "still warming until mark_warm");
        e.mark_warm();
        assert!(!e.search("anything", 3).partial);
    }

    #[test]
    fn adopting_the_lexical_leg_costs_a_re_chunk_and_never_a_re_embed() {
        // The promise that makes hybrid free to adopt: a store built before the
        // lexical index existed keeps its vectors. Deleting `sparse.bin` stands
        // in for exactly that store.
        struct Counting {
            inner: FakeEmbedder,
            docs: Arc<AtomicUsize>,
        }
        impl Embedder for Counting {
            fn dim(&self) -> usize {
                self.inner.dim()
            }
            fn embed_documents(&self, texts: &[String]) -> scout_retrieval::Result<Vec<Vec<f32>>> {
                self.docs.fetch_add(texts.len(), Ordering::Relaxed);
                self.inner.embed_documents(texts)
            }
            fn embed_query(&self, q: &str) -> scout_retrieval::Result<Vec<f32>> {
                self.inner.embed_query(q)
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let vectors = root.join(".vectors");
        write(
            root,
            "a.rs",
            "fn handle_request(req: Request) -> Response {}\n",
        );
        write(root, "b.rs", "fn hash_password(pw: &str) -> Hash {}\n");
        let files = vec!["a.rs".to_string(), "b.rs".to_string()];

        let counted = |docs: &Arc<AtomicUsize>| {
            SemanticEngine::with_embedder(
                root,
                &vectors,
                Box::new(Counting {
                    inner: FakeEmbedder::new(DIM),
                    docs: Arc::clone(docs),
                }),
                chunker(),
                "fake",
            )
        };

        let first = Arc::new(AtomicUsize::new(0));
        {
            let e = counted(&first);
            e.reconcile(&files, &|| false, scout_core::pool::Work::Background);
            e.mark_warm();
            e.flush_to_disk();
        }
        assert!(
            first.load(Ordering::Relaxed) >= 2,
            "the cold build embedded"
        );
        assert!(
            vectors.join("sparse.bin").is_file(),
            "the lexical index is persisted beside the vectors"
        );

        // Remove only the lexical index — the pre-hybrid store.
        std::fs::remove_file(vectors.join("sparse.bin")).unwrap();

        let second = Arc::new(AtomicUsize::new(0));
        let e = counted(&second);
        e.reconcile(&files, &|| false, scout_core::pool::Work::Background);
        assert_eq!(
            second.load(Ordering::Relaxed),
            0,
            "rebuilding the lexical leg must not embed anything"
        );
        // And it really was rebuilt, not merely skipped.
        assert_eq!(e.search("hash_password", 2).matches[0].path, "b.rs");
        e.flush_to_disk();
        assert!(
            vectors.join("sparse.bin").is_file(),
            "and it persists again"
        );
    }

    /// #532: the shared content-addressed cache turns a second root over the same
    /// content — a git worktree, or a re-load — into a near-total hit that embeds
    /// nothing, and any corrupt cache entry falls open to a fresh embed rather
    /// than breaking the build.
    #[test]
    fn a_second_root_reads_the_cache_and_a_corrupt_entry_falls_open() {
        struct Counting {
            inner: FakeEmbedder,
            docs: Arc<AtomicUsize>,
        }
        impl Embedder for Counting {
            fn dim(&self) -> usize {
                self.inner.dim()
            }
            fn embed_documents(&self, texts: &[String]) -> scout_retrieval::Result<Vec<Vec<f32>>> {
                self.docs.fetch_add(texts.len(), Ordering::Relaxed);
                self.inner.embed_documents(texts)
            }
            fn embed_query(&self, q: &str) -> scout_retrieval::Result<Vec<f32>> {
                self.inner.embed_query(q)
            }
        }

        // One shared cache, as `~/.glidermcp/embed-cache/` is shared across roots.
        let cache_dir = tempfile::tempdir().unwrap();
        let files = vec!["a.rs".to_string(), "b.rs".to_string()];

        // Build the same two files under a fresh root, against the shared cache.
        let build = |root: &std::path::Path, docs: &Arc<AtomicUsize>| -> BuildReport {
            let vectors = root.join(".vectors");
            write(
                root,
                "a.rs",
                "fn handle_request(req: Request) -> Response {}\n",
            );
            write(root, "b.rs", "fn hash_password(pw: &str) -> Hash {}\n");
            let e = SemanticEngine::with_embedder_cached(
                root,
                &vectors,
                Box::new(Counting {
                    inner: FakeEmbedder::new(DIM),
                    docs: Arc::clone(docs),
                }),
                chunker(),
                "fake",
                Some(cache_dir.path().to_path_buf()),
                1 << 30,
            );
            let report = e.reconcile(&files, &|| false, scout_core::pool::Work::Background);
            e.mark_warm();
            e.flush_to_disk();
            // The tier really answers from this root's own store.
            assert_eq!(e.search("hash_password", 2).matches[0].path, "b.rs");
            report
        };

        // Root A: cold build. Every file misses and is written through.
        let root_a = tempfile::tempdir().unwrap();
        let first = Arc::new(AtomicUsize::new(0));
        let report_a = build(root_a.path(), &first);
        assert!(
            first.load(Ordering::Relaxed) >= 2,
            "root A embedded its chunks"
        );
        assert_eq!(report_a.cache_hits, 0);
        assert_eq!(
            report_a.cache_misses, 2,
            "two files, two misses, both cached"
        );
        assert_eq!(report_a.embedded_files, 2, "a cold build embeds every file");

        // Root B: a different checkout of the same content. Pure cache hits, no
        // embedding at all — this is the worktree-in-minutes property.
        let root_b = tempfile::tempdir().unwrap();
        let second = Arc::new(AtomicUsize::new(0));
        let report_b = build(root_b.path(), &second);
        assert_eq!(
            second.load(Ordering::Relaxed),
            0,
            "root B embedded nothing — the cache served every file"
        );
        assert_eq!(report_b.cache_hits, 2);
        assert_eq!(report_b.cache_misses, 0);
        // The F4 property: a pure-cache build reports zero *embedded* files, so
        // the index_build telemetry is not corrupted into claiming a full build.
        assert_eq!(
            report_b.embedded_files, 0,
            "a cache-served build embedded nothing"
        );

        // Corrupt every cached entry, then build a third root: the cache must fail
        // open — a fresh embed — rather than serve garbage or error the build.
        // Entries live at cache/<namespace>/<shard>/<entry>, so walk to the files.
        fn corrupt_files(dir: &std::path::Path) {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                let p = entry.path();
                if p.is_dir() {
                    corrupt_files(&p);
                } else {
                    std::fs::write(&p, b"xx").unwrap();
                }
            }
        }
        corrupt_files(cache_dir.path());
        let root_c = tempfile::tempdir().unwrap();
        let third = Arc::new(AtomicUsize::new(0));
        let report_c = build(root_c.path(), &third);
        assert!(
            third.load(Ordering::Relaxed) >= 2,
            "corrupt entries fall open to a fresh embed"
        );
        assert_eq!(
            report_c.cache_hits, 0,
            "nothing was served from the corrupt cache"
        );
    }

    /// The **sequential** planning path must contain a chunker panic exactly as
    /// the parallel one does.
    ///
    /// `gather` splits on `workers <= 1 || paths.len() < 2`, and only the
    /// parallel branch used to catch. That is not a rare corner: a single-file
    /// watcher apply takes this branch on every machine, and *every* batch takes
    /// it wherever the background share is one worker — `WorkerPool` reserves
    /// `capacity.div_ceil(4).max(2)` for interactive work, so a 3-core host
    /// leaves precisely that. It surfaced as a macOS-only CI failure for that
    /// reason alone, and stayed red on `main` for two days because that job runs
    /// on pushes only.
    ///
    /// A one-path batch reaches the same branch on any machine, so this test
    /// fails everywhere without the fix rather than only on a small host.
    #[test]
    fn the_sequential_path_contains_a_chunker_panic_too() {
        struct PanicsOn {
            inner: LineWindowChunker,
            path: &'static str,
        }
        impl Chunker for PanicsOn {
            fn chunk(&self, path: &str, bytes: &[u8]) -> Option<Vec<Chunk>> {
                assert!(path != self.path, "chunker exploded on {path}");
                self.inner.chunk(path, bytes)
            }
            fn scheme(&self) -> &'static str {
                self.inner.scheme()
            }
            fn admits(&self, path: &str) -> bool {
                self.inner.admits(path)
            }
            fn filter_id(&self) -> String {
                self.inner.filter_id()
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(
            root,
            "boom.md",
            "a lease never blocks and never grants zero
",
        );
        let e = SemanticEngine::with_embedder(
            root,
            &root.join(".vectors"),
            Box::new(FakeEmbedder::new(DIM)),
            Box::new(PanicsOn {
                inner: LineWindowChunker::new(40, 10),
                path: "boom.md",
            }),
            "fake",
        );

        // One path, so `paths.len() < 2` selects the sequential branch.
        let files = vec!["boom.md".to_string()];
        let outcome = without_panic_output(|| {
            e.reconcile(&files, &|| false, scout_core::pool::Work::Background);
        });

        assert!(
            outcome.is_ok(),
            "the panic must cost its own file, not the whole batch: uncontained              here, `reconcile` never returns, `mark_warm` never runs, and the              warmer swallows the unwind — so the tier never becomes ready and              never says why"
        );
        assert_eq!(e.len(), 0, "and the file that panicked holds no chunks");
    }

    #[test]
    fn a_reconcile_that_dropped_a_file_leaves_the_lexical_leg_out() {
        // A completed reconcile is not proof the lexical index is complete.
        // `gather` contains a panicking `plan_for` to the file that caused it,
        // so the batch succeeds having quietly dropped one — and for a
        // `SparseOnly` plan that file is *already* in the dense store, so the
        // two legs end up describing different corpora and nothing says so.
        struct PanicsOn {
            inner: LineWindowChunker,
            path: &'static str,
        }
        impl Chunker for PanicsOn {
            fn chunk(&self, path: &str, bytes: &[u8]) -> Option<Vec<Chunk>> {
                assert!(path != self.path, "chunker exploded on {path}");
                self.inner.chunk(path, bytes)
            }
            fn scheme(&self) -> &'static str {
                self.inner.scheme()
            }
            fn admits(&self, path: &str) -> bool {
                self.inner.admits(path)
            }
            fn filter_id(&self) -> String {
                self.inner.filter_id()
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let vectors = root.join(".vectors");
        write(
            root,
            "hit.md",
            "the chunker scheme pins the store version\n",
        );
        write(
            root,
            "boom.md",
            "a lease never blocks and never grants zero\n",
        );
        let files = vec!["hit.md".to_string(), "boom.md".to_string()];

        {
            let e = engine_at(root, &vectors);
            e.reconcile(&files, &|| false, scout_core::pool::Work::Background);
            e.mark_warm();
            e.flush_to_disk();
        }
        // The pre-hybrid store again: complete vectors, no lexical index.
        std::fs::remove_file(vectors.join("sparse.bin")).unwrap();

        let e = SemanticEngine::with_embedder(
            root,
            &vectors,
            Box::new(FakeEmbedder::new(DIM)),
            Box::new(PanicsOn {
                inner: LineWindowChunker::new(40, 10),
                path: "boom.md",
            }),
            "fake",
        );
        without_panic_output(|| {
            e.reconcile(&files, &|| false, scout_core::pool::Work::Background);
        })
        .expect("the panic is contained, so the reconcile itself must not unwind");

        let stats = e.stats(0);
        assert_eq!(stats.chunks, 2, "both files are still in the vector store");
        assert_eq!(
            stats.lexical_chunks, 1,
            "but only one reached the lexical index"
        );
        assert!(
            !SemanticOutcome::fused(
                &e.search("the chunker scheme pins the store version", 4)
                    .matches
            ),
            "so the leg must stay out, even though the reconcile ran every batch"
        );
        assert!(e.flush_to_disk());
        assert!(
            !vectors.join("sparse.bin").exists(),
            "and the short index is not persisted for the next start to trust"
        );
    }

    #[test]
    fn an_incomplete_lexical_index_is_never_persisted() {
        // The gate alone is not enough. The warmer flushes on a timer, and
        // during a rebuild beside a complete dense store `is_warming` is false,
        // so a tick lands mid-rebuild. Persisting there writes a partial index
        // under a version that matches — and the next start accepts it, opens
        // the gate, and fuses against a fraction of the workspace for good,
        // because nothing would ever rebuild it. Same failure the dense side's
        // warm marker exists for.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let vectors = root.join(".vectors");
        write(
            root,
            "hit.md",
            "the chunker scheme pins the store version\n",
        );
        write(
            root,
            "other.md",
            "a lease never blocks and never grants zero\n",
        );
        let files = vec!["hit.md".to_string(), "other.md".to_string()];

        {
            let e = engine_at(root, &vectors);
            e.reconcile(&files, &|| false, scout_core::pool::Work::Background);
            e.mark_warm();
            e.flush_to_disk();
        }
        std::fs::remove_file(vectors.join("sparse.bin")).unwrap();

        let e = engine_at(root, &vectors);
        e.apply(&["hit.md".to_string()], scout_core::pool::Work::Background);
        assert!(e.flush_to_disk(), "the vectors are flushed as usual");
        assert!(
            !vectors.join("sparse.bin").exists(),
            "but the half-built lexical index is not written, or the next start \
             would trust it"
        );

        e.reconcile(&files, &|| false, scout_core::pool::Work::Background);
        assert!(e.flush_to_disk());
        assert!(
            vectors.join("sparse.bin").is_file(),
            "and it is written once the reconcile has examined every path"
        );
        let reopened = engine_at(root, &vectors);
        assert_eq!(
            reopened.stats(0).lexical_chunks,
            2,
            "the persisted index is the complete one"
        );
    }

    #[test]
    fn a_rebuilding_lexical_leg_stays_out_of_the_fusion_until_it_is_complete() {
        // The window every existing store passes through on upgrade. The dense
        // index opens complete and warm-marked, so `warming` is false and the
        // tier answers at once — while the lexical index is empty and fills
        // batch by batch. Fusing there ranks against a corpus still arriving,
        // and `partial` says false the whole time because the dense half really
        // is complete. Until the reconcile finishes the answer is dense-only,
        // which is what the same store returned before hybrid existed.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let vectors = root.join(".vectors");
        write(
            root,
            "hit.md",
            "the chunker scheme pins the persisted store version\n",
        );
        write(
            root,
            "other.md",
            "a lease never blocks and never grants zero\n",
        );
        let files = vec!["hit.md".to_string(), "other.md".to_string()];

        {
            let e = engine_at(root, &vectors);
            e.reconcile(&files, &|| false, scout_core::pool::Work::Background);
            e.mark_warm();
            e.flush_to_disk();
        }
        // The pre-hybrid store: complete vectors, warm marker, no lexical index.
        std::fs::remove_file(vectors.join("sparse.bin")).unwrap();

        let e = engine_at(root, &vectors);
        assert!(
            !e.is_warming(),
            "the dense half is complete and marked, so the tier answers at once"
        );
        // Fill *part* of the lexical index, as the watcher and each reconcile
        // batch do while the rebuild runs. An empty one could not contribute
        // whether it were gated or not, so a test that queried here would pass
        // with the gate removed and guard nothing.
        e.apply(&["hit.md".to_string()], scout_core::pool::Work::Background);
        assert_eq!(
            e.stats(0).lexical_chunks,
            1,
            "one of the two files is indexed lexically — the mid-rebuild state"
        );
        let query = "the chunker scheme pins the persisted store version";
        let before = e.search(query, 4);
        assert!(
            !before.partial,
            "and it does not claim to be partial, which is exactly the problem \
             a fusing lexical leg would hide behind"
        );
        assert!(
            !SemanticOutcome::fused(&before.matches),
            "so the lexical leg must not contribute yet: {:?}",
            before.matches
        );

        e.reconcile(&files, &|| false, scout_core::pool::Work::Background);
        let after = e.search(query, 4);
        assert!(
            SemanticOutcome::fused(&after.matches),
            "and it joins once the reconcile has examined every path: {:?}",
            after.matches
        );
    }

    #[test]
    fn the_score_says_whether_both_legs_found_a_result() {
        // The documented reading of `score`, pinned so the number and its
        // description cannot drift apart: bounded at 2/60, and above 1/60
        // exactly when both legs ranked the chunk.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // One chunk shares the query's words; the others share none, so only
        // the dense leg has an opinion about them.
        write(
            root,
            "hit.md",
            "the chunker scheme pins the persisted store version\n",
        );
        for i in 0..3 {
            write(
                root,
                &format!("miss{i}.md"),
                &format!("unrelated prose number {i}\n"),
            );
        }
        let files: Vec<String> = std::iter::once("hit.md".to_string())
            .chain((0..3).map(|i| format!("miss{i}.md")))
            .collect();
        let e = engine(root);
        e.reconcile(&files, &|| false, scout_core::pool::Work::Background);

        let out = e.search("chunker scheme persisted store", 4);
        let both = 1.0 / 60.0;
        let ceiling = 2.0 / 60.0;
        let hit = out
            .matches
            .iter()
            .find(|m| m.path == "hit.md")
            .expect("the lexical match is returned");
        assert!(
            hit.score > both,
            "both legs ranked it, so it clears 1/60: {}",
            hit.score
        );
        assert!(
            hit.score <= ceiling + 1e-6,
            "and nothing exceeds 2/60: {}",
            hit.score
        );
        for m in out.matches.iter().filter(|m| m.path != "hit.md") {
            assert!(
                m.score <= both + 1e-6,
                "{} shares no term, so only the dense leg ranked it: {}",
                m.path,
                m.score
            );
        }
    }

    #[test]
    fn a_dense_reset_takes_the_lexical_index_with_it() {
        // `files` is rebuilt from the vector store, so a dense reset leaves it
        // empty and `prune_to` with nothing to prune against. A lexical index
        // that survived would keep records for files since deleted and chunk
        // tails since shrunk — invisible to every later reconcile, and skewing
        // the document frequencies and average length that BM25 scores with.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let vectors = root.join(".vectors");
        write(
            root,
            "a.rs",
            "fn handle_request(req: Request) -> Response {}\n",
        );
        write(root, "b.rs", "fn hash_password(pw: &str) -> Hash {}\n");
        let files = vec!["a.rs".to_string(), "b.rs".to_string()];

        {
            let e = engine_at(root, &vectors);
            e.reconcile(&files, &|| false, scout_core::pool::Work::Background);
            e.mark_warm();
            e.flush_to_disk();
            assert_eq!(e.stats(0).lexical_chunks, 2, "both legs hold both chunks");
        }

        // Same chunker, different model: the vector store's version changes and
        // it resets, while the lexical version — tokenizer plus scheme — does not.
        let reopened = SemanticEngine::with_embedder(
            root,
            &vectors,
            Box::new(FakeEmbedder::new(DIM)),
            chunker(),
            "a-different-model",
        );
        let stats = reopened.stats(0);
        assert_eq!(stats.chunks, 0, "the vector store reset, as it must");
        assert_eq!(
            stats.lexical_chunks, 0,
            "and the lexical index went with it rather than outliving the map \
             that could prune it"
        );
    }

    #[test]
    fn a_lexical_index_that_can_be_neither_written_nor_removed_re_arms_the_flush() {
        // Dropping `sparse.bin` is what makes a failed lexical save safe. When
        // the drop *also* fails the store is left in exactly the state the drop
        // exists to prevent — an older generation beside a newer `store.bin`,
        // which `open` accepts because the version pins the scheme and the
        // filter, not the generation. The flush must not report that as clean.
        //
        // A directory at `sparse.bin` fails both: `save` renames its temp onto
        // the path and `remove_file` refuses a directory.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let vectors = root.join(".vectors");
        write(
            root,
            "a.rs",
            "fn handle_request(req: Request) -> Response {}\n",
        );

        let e = engine_at(root, &vectors);
        e.reconcile(
            &["a.rs".to_string()],
            &|| false,
            scout_core::pool::Work::Background,
        );
        std::fs::create_dir_all(vectors.join("sparse.bin")).unwrap();

        assert!(e.flush_to_disk(), "the vectors still land");
        assert!(
            vectors.join("store.bin").is_file(),
            "the vector store was written, so the lexical file beside it is stale"
        );
        assert!(
            e.flush_to_disk(),
            "and the flush re-armed rather than reporting the store clean"
        );
    }

    #[test]
    fn a_quoted_phrase_retrieves_the_file_holding_it() {
        // The failure hybrid exists for. `FakeEmbedder` hashes bytes into a
        // pseudo-vector, so the dense leg carries no meaning at all here — which
        // makes this a clean test that the lexical leg is wired in and reaches
        // the ranking.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(
            root,
            "adr.md",
            "the persisted store version pins the chunker scheme so upgrading re-embeds each provisioned repo once\n",
        );
        for (i, filler) in ["alpha beta", "gamma delta", "epsilon zeta"]
            .iter()
            .enumerate()
        {
            write(
                root,
                &format!("f{i}.md"),
                &format!("{filler} unrelated prose\n"),
            );
        }
        let files: Vec<String> = std::iter::once("adr.md".to_string())
            .chain((0..3).map(|i| format!("f{i}.md")))
            .collect();
        let e = engine(root);
        e.reconcile(&files, &|| false, scout_core::pool::Work::Background);

        assert_eq!(
            e.search("re-embeds each provisioned repo", 4).matches[0].path,
            "adr.md",
            "the quoted phrase reaches the file that holds it"
        );
    }

    #[test]
    fn unchanged_content_is_not_reembedded() {
        struct Counting {
            inner: FakeEmbedder,
            docs: Arc<AtomicUsize>,
        }
        impl Embedder for Counting {
            fn dim(&self) -> usize {
                self.inner.dim()
            }
            fn embed_documents(&self, texts: &[String]) -> scout_retrieval::Result<Vec<Vec<f32>>> {
                self.docs.fetch_add(texts.len(), Ordering::Relaxed);
                self.inner.embed_documents(texts)
            }
            fn embed_query(&self, q: &str) -> scout_retrieval::Result<Vec<f32>> {
                self.inner.embed_query(q)
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "a.rs", "fn a() {}\n");
        let docs = Arc::new(AtomicUsize::new(0));
        let counting = Box::new(Counting {
            inner: FakeEmbedder::new(DIM),
            docs: Arc::clone(&docs),
        });
        let e = SemanticEngine::with_embedder(root, &root.join(".v"), counting, chunker(), "fake");
        let files = vec!["a.rs".to_string()];
        e.reconcile(&files, &|| false, scout_core::pool::Work::Background);
        let after_first = docs.load(Ordering::Relaxed);
        assert!(after_first >= 1, "first pass embeds the file");

        // Same bytes → the freshness hash matches → no re-embed.
        assert!(
            !e.apply(&files, scout_core::pool::Work::Background),
            "unchanged file plans no work"
        );
        let after_second = docs.load(Ordering::Relaxed);
        assert_eq!(
            after_second, after_first,
            "no re-embed on unchanged content"
        );

        // Editing the file makes it stale → re-embed.
        write(root, "a.rs", "fn a() { changed(); }\n");
        assert!(e.apply(&files, scout_core::pool::Work::Background));
        assert!(docs.load(Ordering::Relaxed) > after_second);
    }

    #[test]
    fn edited_content_is_searchable_and_old_text_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let old = "fn original() { compute(); }\n";
        let new = "fn replacement() { render(); }\n";
        write(root, "a.rs", old);
        // A distractor, so "ranks first" means something. Ranking is the only
        // thing worth asserting here: `score` is a **fusion** score, derived
        // from each leg's ordering, so with one chunk in the index every query
        // scores identically and a comparison of magnitudes says nothing.
        write(root, "b.rs", "fn unrelated() { sleep(); }\n");
        let e = engine(root);
        let files = vec!["a.rs".to_string(), "b.rs".to_string()];
        e.reconcile(&files, &|| false, scout_core::pool::Work::Background);

        write(root, "a.rs", new);
        e.apply(&files, scout_core::pool::Work::Background);
        assert_eq!(e.len(), 2, "replaced in place, not appended");
        assert_eq!(
            e.search(new, 2).matches[0].path,
            "a.rs",
            "the current content retrieves the file that holds it"
        );
        assert!(
            e.search(old, 2)
                .matches
                .iter()
                .all(|m| !m.preview.contains("original")),
            "the replaced text is gone from the index"
        );
    }

    #[test]
    fn deleting_a_file_removes_its_chunks() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "a.rs", "fn a() {}\n");
        write(root, "b.rs", "fn b() {}\n");
        let e = engine(root);
        e.reconcile(
            &["a.rs".to_string(), "b.rs".to_string()],
            &|| false,
            scout_core::pool::Work::Background,
        );
        assert_eq!(e.len(), 2);

        std::fs::remove_file(root.join("a.rs")).unwrap();
        assert!(e.apply(&["a.rs".to_string()], scout_core::pool::Work::Background));
        assert_eq!(e.len(), 1, "a.rs chunks removed");
        assert!(
            e.search("fn a() {}\n", 5)
                .matches
                .iter()
                .all(|m| m.path != "a.rs")
        );
    }

    #[test]
    fn deleting_a_directory_prunes_the_subtree() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "d/a.rs", "fn a() {}\n");
        write(root, "d/sub/b.rs", "fn b() {}\n");
        write(root, "keep.rs", "fn keep() {}\n");
        let e = engine(root);
        e.reconcile(
            &[
                "d/a.rs".to_string(),
                "d/sub/b.rs".to_string(),
                "keep.rs".to_string(),
            ],
            &|| false,
            scout_core::pool::Work::Background,
        );
        assert_eq!(e.len(), 3);

        std::fs::remove_dir_all(root.join("d")).unwrap();
        // The watcher may report only the directory path on a subtree delete.
        assert!(e.apply(&["d".to_string()], scout_core::pool::Work::Background));
        assert_eq!(e.len(), 1, "only keep.rs remains");
        assert_eq!(e.search("fn keep() {}\n", 3).matches[0].path, "keep.rs");
    }

    #[test]
    fn sync_membership_prunes_newly_ignored_and_embeds_newly_visible() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "keep.rs", "fn keep() {}\n");
        write(root, "secret.rs", "fn secret() {}\n");
        write(root, "revealed.rs", "fn revealed() {}\n");
        let e = engine(root);
        // Initially keep + secret are members; revealed is ignored.
        e.reconcile(
            &["keep.rs".to_string(), "secret.rs".to_string()],
            &|| false,
            scout_core::pool::Work::Background,
        );
        assert_eq!(e.len(), 2);

        // An ignore-rule edit re-scopes the tree: secret is now ignored, revealed
        // is now visible. Only the lexical membership knows that — the raw watcher
        // batch would just be ".gitignore" — so the tier re-aligns to membership.
        assert!(e.sync_membership(
            &["keep.rs".to_string(), "revealed.rs".to_string()],
            scout_core::pool::Work::Background
        ));
        assert_eq!(e.len(), 2, "secret pruned, revealed embedded");
        assert!(
            e.search("fn secret() {}\n", 5)
                .matches
                .iter()
                .all(|m| m.path != "secret.rs"),
            "a newly-ignored file is no longer semantically searchable"
        );
        assert_eq!(
            e.search("fn revealed() {}\n", 1).matches[0].path,
            "revealed.rs",
            "a newly-visible file was embedded"
        );
    }

    #[test]
    fn reconcile_stops_when_cancelled() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for i in 0..4 {
            write(root, &format!("f{i}.rs"), &format!("fn f{i}() {{}}\n"));
        }
        let files: Vec<String> = (0..4).map(|i| format!("f{i}.rs")).collect();
        let e = engine(root);
        // A warm cancelled before its first batch embeds nothing, so shutdown does
        // not have to wait out a whole repo's embeddings.
        assert!(
            !e.reconcile(&files, &|| true, scout_core::pool::Work::Background)
                .built_anything()
        );
        assert_eq!(e.len(), 0, "cancelled before any batch ran");
        // Uncancelled, the same reconcile indexes everything.
        assert_eq!(
            e.reconcile(&files, &|| false, scout_core::pool::Work::Background)
                .embedded_files,
            4
        );
        assert_eq!(e.len(), 4);
    }

    #[test]
    fn shrinking_a_file_deletes_the_stale_tail() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let big: String = (1..=100).map(|i| format!("line {i}\n")).collect();
        write(root, "a.rs", &big);
        let e = engine(root);
        let files = vec!["a.rs".to_string()];
        e.reconcile(&files, &|| false, scout_core::pool::Work::Background);
        assert_eq!(e.len(), 3, "100 lines @ size40/step30 → 3 windows");

        write(root, "a.rs", "line 1\nline 2\n");
        e.apply(&files, scout_core::pool::Work::Background);
        assert_eq!(e.len(), 1, "shrunk to one chunk; stale tail deleted");
    }

    #[test]
    fn binary_or_non_utf8_overwrite_prunes_chunks() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "a.rs", "fn a() {}\n");
        let e = engine(root);
        let files = vec!["a.rs".to_string()];
        e.reconcile(&files, &|| false, scout_core::pool::Work::Background);
        assert_eq!(e.len(), 1);

        std::fs::write(root.join("a.rs"), b"\xff\x00\xfe binary\n").unwrap();
        e.apply(&files, scout_core::pool::Work::Background);
        assert_eq!(e.len(), 0, "non-UTF-8/binary → chunks pruned");
        // And it's remembered as no-chunks, so a second apply plans no work.
        assert!(!e.apply(&files, scout_core::pool::Work::Background));
    }

    #[test]
    fn persistence_round_trip_rebuilds_files_and_freshness() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let vectors = root.join(".vectors");
        write(root, "a.rs", "fn handle() {}\n");
        {
            let e = SemanticEngine::with_embedder(
                root,
                &vectors,
                Box::new(FakeEmbedder::new(DIM)),
                chunker(),
                "fake",
            );
            e.reconcile(
                &["a.rs".to_string()],
                &|| false,
                scout_core::pool::Work::Background,
            );
            assert!(e.flush_to_disk(), "dirty store is saved");
            e.mark_warm();
        }
        // Reopen from the same vectors dir with the same model + chunker identity.
        let e2 = SemanticEngine::with_embedder(
            root,
            &vectors,
            Box::new(FakeEmbedder::new(DIM)),
            chunker(),
            "fake",
        );
        assert_eq!(e2.len(), 1, "records reloaded from disk");
        assert!(
            !e2.is_warming(),
            "a store certified by a completed warm answers immediately instead of \
             waiting out a re-hash of the workspace"
        );
        assert_eq!(
            e2.search("fn handle() {}\n", 1).matches[0].path,
            "a.rs",
            "ranking survives the round-trip"
        );
        // The file map was rebuilt, so unchanged content now skips re-embedding.
        assert!(
            !e2.apply(&["a.rs".to_string()], scout_core::pool::Work::Background),
            "freshness survived restart"
        );
    }

    /// Same behaviour as line-window, distinct `scheme` — to prove a chunker
    /// change alone (same model, same content) discards the store.
    struct SchemeChunker(&'static str);
    impl Chunker for SchemeChunker {
        fn chunk(&self, path: &str, bytes: &[u8]) -> Option<Vec<Chunk>> {
            LineWindowChunker::new(40, 10).chunk(path, bytes)
        }
        fn scheme(&self) -> &'static str {
            self.0
        }
    }

    /// Write and persist a store under `model_id` + `scheme`, then reopen under a
    /// possibly-different identity; return the reopened chunk count.
    fn reopen_len(
        model_id_first: &str,
        scheme_first: &'static str,
        model_id: &str,
        scheme: &'static str,
    ) -> usize {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let vectors = root.join(".vectors");
        write(root, "a.rs", "fn a() {}\n");
        {
            let e = SemanticEngine::with_embedder(
                root,
                &vectors,
                Box::new(FakeEmbedder::new(DIM)),
                Box::new(SchemeChunker(scheme_first)),
                model_id_first,
            );
            e.reconcile(
                &["a.rs".to_string()],
                &|| false,
                scout_core::pool::Work::Background,
            );
            e.flush_to_disk();
        }
        SemanticEngine::with_embedder(
            root,
            &vectors,
            Box::new(FakeEmbedder::new(DIM)),
            Box::new(SchemeChunker(scheme)),
            model_id,
        )
        .len()
    }

    #[test]
    fn a_restart_against_a_valid_store_reports_no_build() {
        // The reconcile at every start looks identical from the outside whether
        // it built the repository or merely verified it. Measuring the build
        // from the store's size therefore reports a two-second validation as a
        // build of the whole repository, and since restarts vastly outnumber
        // first builds, they would be most of the data.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let vectors = root.join(".vectors");
        let files: Vec<String> = (0..4).map(|i| format!("f{i}.rs")).collect();
        for (i, f) in files.iter().enumerate() {
            write(root, f, &format!("fn f{i}() {{}}\n"));
        }

        let first = {
            let e = SemanticEngine::with_embedder(
                root,
                &vectors,
                Box::new(FakeEmbedder::new(DIM)),
                Box::new(SchemeChunker("s")),
                "m",
            );
            let report = e.reconcile(&files, &|| false, scout_core::pool::Work::Background);
            e.mark_warm();
            e.flush_to_disk();
            report
        };
        assert_eq!(first.embedded_files, 4, "the first start built everything");
        assert!(first.built_anything());

        let restarted = SemanticEngine::with_embedder(
            root,
            &vectors,
            Box::new(FakeEmbedder::new(DIM)),
            Box::new(SchemeChunker("s")),
            "m",
        );
        let again = restarted.reconcile(&files, &|| false, scout_core::pool::Work::Background);
        assert_eq!(restarted.len(), first.embedded_chunks, "same store");
        assert_eq!(again.embedded_files, 0, "nothing was re-embedded");
        assert!(!again.built_anything(), "so this was not a build");

        // One file edited: a real, small build, reported at its own size rather
        // than as the whole store.
        write(root, "f1.rs", "fn f1() { changed(); }\n");
        let incremental =
            restarted.reconcile(&files, &|| false, scout_core::pool::Work::Background);
        assert_eq!(incremental.embedded_files, 1);
        assert!(incremental.built_anything());
    }

    #[test]
    fn an_interrupted_warm_is_not_mistaken_for_a_complete_store() {
        // A cold warm that is cut short still persists what it managed to embed
        // (the periodic flusher, or the shutdown flush). On the next start that
        // store is non-empty but covers only part of the repo — so it must NOT
        // be treated as ready, or `find target=semantic` would answer from a
        // fraction of the workspace while reporting complete results.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let vectors = root.join(".vectors");
        write(root, "a.rs", "fn a() {}\n");
        write(root, "b.rs", "fn b() {}\n");
        {
            let e = engine_at(root, &vectors);
            // Only one of the two files: the warm was interrupted here, so
            // `mark_warm` is never reached.
            e.reconcile(
                &["a.rs".to_string()],
                &|| false,
                scout_core::pool::Work::Background,
            );
            assert!(e.flush_to_disk(), "the partial store is persisted");
        }
        let resumed = engine_at(root, &vectors);
        assert_eq!(
            resumed.len(),
            1,
            "the partial store is reused, not discarded"
        );
        assert!(
            resumed.is_warming(),
            "but it is still warming: no completed warm ever certified it"
        );

        // Now finish the warm; that certifies the store for the next process.
        resumed.reconcile(
            &["a.rs".to_string(), "b.rs".to_string()],
            &|| false,
            scout_core::pool::Work::Background,
        );
        resumed.flush_to_disk();
        resumed.mark_warm();
        drop(resumed);

        let restarted = engine_at(root, &vectors);
        assert!(
            !restarted.is_warming(),
            "a completed warm makes the next start ready immediately"
        );
    }

    #[test]
    fn a_scheme_change_invalidates_the_completeness_marker() {
        // The marker names the version it certifies, so it can never vouch for a
        // store rebuilt under a different model or chunker.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let vectors = root.join(".vectors");
        write(root, "a.rs", "fn a() {}\n");
        {
            let e = SemanticEngine::with_embedder(
                root,
                &vectors,
                Box::new(FakeEmbedder::new(DIM)),
                Box::new(SchemeChunker("line")),
                "m",
            );
            e.reconcile(
                &["a.rs".to_string()],
                &|| false,
                scout_core::pool::Work::Background,
            );
            e.flush_to_disk();
            e.mark_warm();
        }
        let after_upgrade = SemanticEngine::with_embedder(
            root,
            &vectors,
            Box::new(FakeEmbedder::new(DIM)),
            Box::new(SchemeChunker("decl")),
            "m",
        );
        assert_eq!(after_upgrade.len(), 0, "the store was discarded");
        assert!(
            after_upgrade.is_warming(),
            "and the stale marker does not certify the rebuilt store"
        );
    }

    #[test]
    fn a_model_or_scheme_change_discards_the_store() {
        // Same identity → the store is reused.
        assert_eq!(
            reopen_len("m", "line", "m", "line"),
            1,
            "same identity reused"
        );
        // A model swap → discarded (same content, new vector space).
        assert_eq!(
            reopen_len("m1", "line", "m2", "line"),
            0,
            "model swap discards"
        );
        // A chunker-scheme change → discarded (same model, new boundaries). This
        // is the B4.4 upgrade path: line-window store → declaration chunker.
        assert_eq!(
            reopen_len("m", "line", "m", "decl"),
            0,
            "scheme change discards"
        );
    }

    #[test]
    fn one_file_cannot_take_every_place_in_a_ranked_result() {
        // The measured defect: a long document's adjacent chunks score alike
        // and arrive together, so one file crowds out every other. Here `big.rs`
        // is long enough to produce many chunks of near-identical text, while
        // three other files hold one chunk each.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let body = "fn repeated_topic() { shared_words_here(); }\n";
        write(root, "big.rs", &body.repeat(300));
        for other in ["a.rs", "b.rs", "c.rs"] {
            write(root, other, body);
        }
        let e = engine(root);
        let files: Vec<String> = ["big.rs", "a.rs", "b.rs", "c.rs"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        e.reconcile(&files, &|| false, scout_core::pool::Work::Background);
        assert!(e.len() > 5, "big.rs produced many chunks: {}", e.len());

        let hits = e.search(body, 4).matches;
        let from_big = hits.iter().filter(|m| m.path == "big.rs").count();
        assert!(
            from_big <= CHUNKS_PER_PATH,
            "at most {CHUNKS_PER_PATH} places go to one file, got {from_big}: {:?}",
            hits.iter().map(|m| m.path.as_str()).collect::<Vec<_>>()
        );
        assert!(
            hits.iter().any(|m| m.path != "big.rs"),
            "the other files get a place"
        );
    }

    #[test]
    fn every_page_is_a_prefix_of_one_order() {
        // `tools.rs` pages by asking for `k = skip + take` and slicing. If the
        // cap's ordering depended on `k`, a later page would reorder the prefix
        // page one already returned, so a hit could arrive twice or vanish. The
        // corpus is deliberately lopsided — one file with many chunks, several
        // with one — because that is when the cap moves things around most.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let body = "fn shared_subject() { common_words(); }\n";
        // `many.rs` must hold more chunks than a small `k` would ever look at,
        // and match the query better than the one-chunk files, so that a
        // horizon of `k * 5` sees only `many.rs` at page one and discovers the
        // others only when `k` grows. 1,810 lines is ~60 windows at 40/10.
        let query = body.repeat(40);
        write(root, "many.rs", &body.repeat(1810));
        let mut files = vec!["many.rs".to_string()];
        for i in 0..6 {
            let p = format!("one{i}.rs");
            write(
                root,
                &p,
                &format!("fn shared_subject_{i}() {{ common_words(); }}\n"),
            );
            files.push(p);
        }
        let e = engine(root);
        e.reconcile(&files, &|| false, scout_core::pool::Work::Background);
        assert!(e.len() > 50, "many.rs dominates the ranking: {}", e.len());

        let full: Vec<(String, usize)> = e
            .search(&query, 15)
            .matches
            .into_iter()
            .map(|m| (m.path, m.start_line))
            .collect();
        assert!(full.len() >= 6, "enough results to page: {}", full.len());

        // Every prefix length must agree with the longest list, which is what
        // makes `skip`/`take` slicing sound.
        for k in 1..=full.len() {
            let page: Vec<(String, usize)> = e
                .search(&query, k)
                .matches
                .into_iter()
                .map(|m| (m.path, m.start_line))
                .collect();
            assert_eq!(
                page,
                full[..k.min(full.len())],
                "k={k} must be the first {k} of the k={} order",
                full.len()
            );
        }
    }

    #[test]
    fn the_cap_re_ranks_rather_than_truncating() {
        // A query whose answer genuinely lives in one file must still get `k`
        // results. The cap orders them behind the other files; it drops none.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let body = "fn only_place() { unique_topic(); }\n";
        write(root, "only.rs", &body.repeat(300));
        let e = engine(root);
        e.reconcile(
            &["only.rs".to_string()],
            &|| false,
            scout_core::pool::Work::Background,
        );
        let available = e.len();
        assert!(available >= 5, "one file, many chunks: {available}");

        let hits = e.search(body, 5).matches;
        assert_eq!(
            hits.len(),
            5,
            "every place is filled from the one file that has the answer"
        );
        assert!(hits.iter().all(|m| m.path == "only.rs"));
    }

    #[test]
    fn the_draw_order_takes_the_largest_file_first() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "small.rs", "fn s() {}\n");
        write(root, "big.rs", &"fn b() {}\n".repeat(100));
        write(root, "medium.rs", &"fn m() {}\n".repeat(10));
        let paths = vec![
            "small.rs".to_string(),
            "big.rs".to_string(),
            "medium.rs".to_string(),
        ];
        let drawn: Vec<&str> = draw_order(root, chunker().as_ref(), &paths)
            .into_iter()
            .map(|i| paths[i].as_str())
            .collect();
        assert_eq!(
            drawn,
            vec!["big.rs", "medium.rs", "small.rs"],
            "largest first, so a batch's tail is made of its smallest files"
        );
    }

    #[test]
    fn paths_with_no_work_sort_last_however_large_they_look() {
        // A vanished path plans a cheap Remove, a directory yields nothing, and a
        // file over the scan cap is rejected before it is chunked. None of them
        // costs an embedding, so none may lead a batch — which a naive
        // sort-by-size would let the 24 MB one do.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "real.rs", "fn a() {}\n");
        std::fs::create_dir_all(root.join("adir")).unwrap();
        std::fs::File::create(root.join("huge.rs"))
            .unwrap()
            .set_len(MAX_SCAN_FILE_BYTES + 1)
            .unwrap();
        let paths = vec![
            "huge.rs".to_string(),
            "gone.rs".to_string(),
            "adir".to_string(),
            "real.rs".to_string(),
        ];
        let drawn: Vec<&str> = draw_order(root, chunker().as_ref(), &paths)
            .into_iter()
            .map(|i| paths[i].as_str())
            .collect();
        assert_eq!(drawn[0], "real.rs", "the only path with work leads");
        assert_eq!(
            &drawn[1..],
            &["huge.rs", "gone.rs", "adir"],
            "and the work-free paths keep the caller's order, so a batch plans \
             the same way twice"
        );
    }

    #[test]
    fn gather_returns_plans_in_the_callers_order_not_the_draw_order() {
        // The two orders are now different by design, and the commit depends on
        // the caller's: it applies plans in sequence, so for a path named twice
        // in one batch the later entry must win. Sizes here make the draw order
        // the exact reverse of the caller's, so a plan carrying its draw position
        // instead of its own index reverses the result and fails this.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let files: Vec<String> = (0..8).map(|i| format!("f{i}.rs")).collect();
        for (i, f) in files.iter().enumerate() {
            write(root, f, &format!("fn f{i}() {{}}\n").repeat(i + 1));
        }
        assert_eq!(
            draw_order(root, chunker().as_ref(), &files),
            vec![7, 6, 5, 4, 3, 2, 1, 0],
            "the draw order really is the reverse of the caller's here"
        );

        let e = engine(root);
        let planned: Vec<String> = e
            .gather(&files, scout_core::pool::Work::Background)
            .into_iter()
            .map(|p| match p {
                PathPlan::Embed { path, .. } => path,
                PathPlan::SparseOnly { path, .. } => path,
                PathPlan::NoChunks { path, .. } => path,
                PathPlan::Remove(path) => path,
            })
            .collect();
        assert_eq!(planned, files, "planned largest first, returned in order");
    }

    /// Stands in for the production `is_low_signal` rule, which lives in the
    /// server layer: one path rejected by name, everything else line-windowed.
    struct RejectingChunker(&'static str);

    impl Chunker for RejectingChunker {
        fn chunk(&self, path: &str, bytes: &[u8]) -> Option<Vec<Chunk>> {
            if !self.admits(path) {
                return None;
            }
            LineWindowChunker::new(40, 10).chunk(path, bytes)
        }
        fn scheme(&self) -> &'static str {
            "reject"
        }
        fn admits(&self, path: &str) -> bool {
            path != self.0
        }
    }

    /// The freshness hash the engine recorded for `path`, or `None` if unseen.
    fn stored_hash(e: &SemanticEngine, path: &str) -> Option<[u8; 32]> {
        e.inner
            .read()
            .unwrap_or_else(|x| x.into_inner())
            .files
            .get(path)
            .map(|f| f.hash)
    }

    #[test]
    fn stats_name_why_each_file_holds_nothing_and_which_cost_the_most() {
        // The report exists so a caller can find what took a hand-built harness
        // to find three times this session. It must separate the reasons -- a
        // repository whose files are mostly binary needs a different response
        // from one whose chunker refused them.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "big.rs", &"fn a() { b(); }\n".repeat(400));
        write(root, "small.rs", "fn s() {}\n");
        write(root, "skip.rs", "fn skipped() {}\n");
        std::fs::write(root.join("icon.png"), b"\x89PNG\x00\x00 nope\n").unwrap();
        std::fs::File::create(root.join("huge.rs"))
            .unwrap()
            .set_len(MAX_SCAN_FILE_BYTES + 1)
            .unwrap();

        let e = SemanticEngine::with_embedder(
            root,
            &root.join(".v"),
            Box::new(FakeEmbedder::new(DIM)),
            Box::new(RejectingChunker("skip.rs")),
            "fake",
        );
        let files: Vec<String> = ["big.rs", "small.rs", "skip.rs", "icon.png", "huge.rs"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        e.reconcile(&files, &|| false, scout_core::pool::Work::Background);

        let stats = e.stats(3);
        assert_eq!(stats.embedded_files, 2, "big.rs and small.rs");
        assert_eq!(stats.examined_files, files.len());
        assert_eq!(stats.chunks, e.len());
        assert_eq!(
            stats.withdrawn,
            vec![
                ("binary".to_string(), 1),
                ("filtered".to_string(), 1),
                ("oversized".to_string(), 1),
            ],
            "each reason counted separately, sorted for a stable report"
        );
        assert_eq!(
            stats.costliest.first().map(|(p, _)| p.as_str()),
            Some("big.rs"),
            "the file dominating the build is named first: {:?}",
            stats.costliest
        );
        assert!(stats.costliest.len() <= 3, "capped at the requested count");
        assert!(
            stats.withdrawn_complete,
            "the reconcile examined everything"
        );
    }

    #[test]
    fn a_file_that_changes_withdrawal_category_reports_the_new_one() {
        // Every unread category shares UNREAD_HASH, so a plan keyed on the hash
        // alone sees no change when a file moves between two of them, and
        // `server_status.withdrawn` keeps naming the category the file left.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let files = vec!["shifty.rs".to_string()];
        std::fs::write(root.join("shifty.rs"), b"\x00\x01binary\n").unwrap();

        let e = engine(root);
        e.reconcile(&files, &|| false, scout_core::pool::Work::Background);
        assert_eq!(
            e.stats(3).withdrawn,
            vec![("binary".to_string(), 1)],
            "binary by the sniff"
        );

        // Same path, still unreadable, different reason.
        std::fs::File::create(root.join("shifty.rs"))
            .unwrap()
            .set_len(MAX_SCAN_FILE_BYTES + 1)
            .unwrap();
        e.apply(&files, scout_core::pool::Work::Background);
        assert_eq!(
            e.stats(3).withdrawn,
            vec![("oversized".to_string(), 1)],
            "the reason has to follow the file"
        );
    }

    #[test]
    fn a_resumed_partial_build_is_not_a_cold_build() {
        // `is_warming` is true for both an empty store and a partial one left by
        // an interrupted warm. Only the first is a build from nothing; the
        // second embeds just what the previous run missed, so reporting it as
        // cold would record a fraction of the work as the whole of it.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let vectors = root.join(".v");
        let files: Vec<String> = (0..4).map(|i| format!("f{i}.rs")).collect();
        for (i, f) in files.iter().enumerate() {
            write(root, f, &format!("fn f{i}() {{}}\n"));
        }
        let build = |v: &Path| {
            SemanticEngine::with_embedder(
                root,
                v,
                Box::new(FakeEmbedder::new(DIM)),
                Box::new(SchemeChunker("s")),
                "m",
            )
        };

        {
            let first = build(&vectors);
            assert!(first.started_empty(), "no vectors yet: a real cold build");
            // Embed some, then persist without ever marking the warm complete —
            // what a cold build interrupted after a periodic flush leaves.
            first.apply(&files[..2], scout_core::pool::Work::Background);
            first.flush_to_disk();
        }

        let resumed = build(&vectors);
        assert!(
            resumed.is_warming(),
            "no completion marker, so still warming"
        );
        assert!(
            !resumed.started_empty(),
            "but it did not start from nothing, so it is a catch-up"
        );
        let report = resumed.reconcile(&files, &|| false, scout_core::pool::Work::Background);
        assert_eq!(
            report.embedded_files, 2,
            "only the two the first run missed"
        );
    }

    #[test]
    fn withdrawal_counts_announce_themselves_as_partial_after_a_restart() {
        // A withdrawn file holds no vectors, so the store has no record of it and
        // `rebuild_file_map` cannot restore one. On the next start the counts are
        // therefore empty until the reconcile re-examines each path -- and that
        // reconcile runs *behind* a store that already reports Ready, so an empty
        // `withdrawn` would read as "nothing is filtered in your repository"
        // during exactly the window where it means "I have not looked yet".
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let vectors = root.join(".v");
        write(root, "keep.rs", "fn keep() {}\n");
        write(root, "skip.rs", "fn skipped() {}\n");
        let files = vec!["keep.rs".to_string(), "skip.rs".to_string()];

        let build = |v: &Path| {
            SemanticEngine::with_embedder(
                root,
                v,
                Box::new(FakeEmbedder::new(DIM)),
                Box::new(RejectingChunker("skip.rs")),
                "fake",
            )
        };

        {
            let e = build(&vectors);
            assert!(
                !e.stats(3).withdrawn_complete,
                "not even a fresh engine has examined anything yet"
            );
            e.reconcile(&files, &|| false, scout_core::pool::Work::Background);
            let stats = e.stats(3);
            assert_eq!(stats.withdrawn, vec![("filtered".to_string(), 1)]);
            assert!(stats.withdrawn_complete);
            e.mark_warm();
            e.flush_to_disk();
        }

        // Restarted against that same complete store, before any reconcile.
        let restarted = build(&vectors);
        let before = restarted.stats(3);
        assert!(!restarted.is_warming(), "the store is complete and marked");
        assert!(
            before.withdrawn.is_empty(),
            "the reason did not survive: {:?}",
            before.withdrawn
        );
        assert!(
            !before.withdrawn_complete,
            "so it must not present that emptiness as an answer"
        );

        restarted.reconcile(&files, &|| false, scout_core::pool::Work::Background);
        let after = restarted.stats(3);
        assert_eq!(
            after.withdrawn,
            vec![("filtered".to_string(), 1)],
            "rebuilt"
        );
        assert!(after.withdrawn_complete);
    }

    #[test]
    fn a_cancelled_reconcile_leaves_the_withdrawal_counts_partial() {
        // The other half: a warm cut short has not examined everything, so the
        // counts it produced are a running total whatever they contain.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let files: Vec<String> = (0..4).map(|i| format!("f{i}.rs")).collect();
        for (i, f) in files.iter().enumerate() {
            write(root, f, &format!("fn f{i}() {{}}\n"));
        }
        let e = engine(root);
        e.reconcile(&files, &|| true, scout_core::pool::Work::Background);
        assert!(!e.stats(3).withdrawn_complete, "cancelled before any batch");
        e.reconcile(&files, &|| false, scout_core::pool::Work::Background);
        assert!(e.stats(3).withdrawn_complete);
    }

    #[test]
    fn a_file_that_yields_no_chunks_is_never_read() {
        // Proven by the hash rather than by instrumenting the filesystem: the
        // sentinel is only reachable on a path that returned before hashing any
        // content. Two files hold byte-identical text, so if the rejected one
        // had been read its hash would equal the admitted one's.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let body = "fn same() { identical(); }\n";
        write(root, "keep.rs", body);
        write(root, "skip.rs", body);
        // Binary by the 8 KiB sniff, and over the scan cap — the two content
        // rejections `read_scannable` makes before pulling a body into memory.
        std::fs::write(root.join("icon.png"), b"\x89PNG\x00\x00 not text\n").unwrap();
        std::fs::File::create(root.join("huge.rs"))
            .unwrap()
            .set_len(MAX_SCAN_FILE_BYTES + 1)
            .unwrap();

        let e = SemanticEngine::with_embedder(
            root,
            &root.join(".v"),
            Box::new(FakeEmbedder::new(DIM)),
            Box::new(RejectingChunker("skip.rs")),
            "fake",
        );
        e.reconcile(
            &[
                "keep.rs".to_string(),
                "skip.rs".to_string(),
                "icon.png".to_string(),
                "huge.rs".to_string(),
            ],
            &|| false,
            scout_core::pool::Work::Background,
        );

        for path in ["skip.rs", "icon.png", "huge.rs"] {
            assert_eq!(
                stored_hash(&e, path),
                Some(UNREAD_HASH),
                "{path} must be recorded without its content ever being hashed"
            );
        }
        let kept = stored_hash(&e, "keep.rs").expect("keep.rs was planned");
        assert_ne!(kept, UNREAD_HASH, "an admitted file hashes its content");
        assert_eq!(e.len(), 1, "only keep.rs is in the index");

        // And a second pass plans nothing at all for them.
        assert!(
            !e.apply(
                &[
                    "skip.rs".to_string(),
                    "icon.png".to_string(),
                    "huge.rs".to_string()
                ],
                scout_core::pool::Work::Background
            ),
            "the sentinel is remembered, so no path is re-examined"
        );
    }

    #[test]
    fn the_sentinel_does_not_pin_a_binary_file_that_becomes_text() {
        // The sentinel stands in for a content hash, so it must never look
        // "unchanged" when the content becomes readable.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("a.rs"), b"\x00\x00 binary\n").unwrap();
        let e = engine(root);
        let files = vec!["a.rs".to_string()];
        e.reconcile(&files, &|| false, scout_core::pool::Work::Background);
        assert_eq!(e.len(), 0, "binary yields no chunks");
        assert_eq!(stored_hash(&e, "a.rs"), Some(UNREAD_HASH));

        write(root, "a.rs", "fn now_text() { readable(); }\n");
        assert!(
            e.apply(&files, scout_core::pool::Work::Background),
            "becoming text is a change"
        );
        assert_eq!(e.len(), 1);
        assert_eq!(
            e.search("fn now_text() { readable(); }\n", 1).matches[0].path,
            "a.rs"
        );
    }

    #[test]
    fn a_rejected_path_costs_nothing_and_sorts_last() {
        // The cost model has to agree with `plan_for`: a path the chunker will
        // not admit is never read, so scheduling it first would spend the front
        // of a batch on a file that produces nothing.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "pnpm-lock.yaml", &"dep: 1\n".repeat(2000));
        write(root, "small.rs", "fn s() {}\n");
        let rejecting = RejectingChunker("pnpm-lock.yaml");
        assert_eq!(plan_cost(root, &rejecting, "pnpm-lock.yaml"), 0);
        assert!(plan_cost(root, &rejecting, "small.rs") > 0);

        let paths = vec!["pnpm-lock.yaml".to_string(), "small.rs".to_string()];
        let drawn: Vec<&str> = draw_order(root, &rejecting, &paths)
            .into_iter()
            .map(|i| paths[i].as_str())
            .collect();
        assert_eq!(
            drawn,
            vec!["small.rs", "pnpm-lock.yaml"],
            "the far larger lockfile is drawn last, because it costs nothing"
        );
    }

    #[test]
    fn apply_is_total_on_embed_error_and_bad_paths() {
        struct Erring;
        impl Embedder for Erring {
            fn dim(&self) -> usize {
                DIM
            }
            fn embed_documents(&self, _: &[String]) -> scout_retrieval::Result<Vec<Vec<f32>>> {
                Err(Error::Embed("boom".to_string()))
            }
            fn embed_query(&self, _: &str) -> scout_retrieval::Result<Vec<f32>> {
                Err(Error::Embed("boom".to_string()))
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "a.rs", "fn a() {}\n");
        let e = SemanticEngine::with_embedder(
            root,
            &root.join(".v"),
            Box::new(Erring),
            chunker(),
            "fake",
        );
        // Embed error leaves the index empty (no panic), and a vanished path /
        // a directory in the batch are handled without panicking.
        let _ = e.apply(
            &[
                "a.rs".to_string(),
                "does_not_exist.rs".to_string(),
                ".".to_string(),
            ],
            scout_core::pool::Work::Background,
        );
        assert_eq!(e.len(), 0, "nothing indexed, nothing panicked");
        // A failing query embed yields an empty, partial result — never an error.
        let out = e.search("q", 5);
        assert!(out.matches.is_empty() && out.partial);
    }
}
