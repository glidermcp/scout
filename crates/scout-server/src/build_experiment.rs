//! What does a cold embedding build cost on this machine? — an opt-in
//! measurement, not a gate.
//!
//! `semantic-performance.md` sets the rule this harness exists to obey: **a
//! performance claim about this tier needs a whole-system number from a real
//! repository. A benchmark of one phase is a hypothesis.** Batching the forward
//! pass was rejected because a phase benchmark said it would win and the whole
//! build said it lost by 25%.
//!
//! So this measures the production path, not a replica: `SemanticEngine::load`
//! with the real `DeclarationChunker`, the real `WorkerPool`, and the real
//! `reconcile` the warmer calls. The only thing it leaves out is provisioning,
//! which is a one-time download and not part of a build.
//!
//! It reports **wall clock and CPU-seconds together**, because a change that
//! lowers wall clock by raising core count has made nothing cheaper.
//!
//! Run the CPU arm:
//! ```text
//! SCOUT_TEST_MODEL_DIR=~/.glidermcp/models/snowflake-arctic-embed-xs \
//! SCOUT_EXPERIMENT_ROOT=/path/to/a/repository/that/is/not/this/one \
//! SCOUT_EXPERIMENT_DEVICE=cpu \
//!   cargo test --release -p scout-server --bin scout what_a_cold_build_costs \
//!     -- --nocapture --ignored
//! ```
//!
//! A **GPU arm needs its feature**, or the tier falls back to the CPU and the
//! arm measures the wrong device — so `--features metal` is part of the command,
//! not an optimization of it:
//! ```text
//! SCOUT_EXPERIMENT_DEVICE=metal \
//!   cargo test --release -p scout-server --features metal --bin scout \
//!     what_a_cold_build_costs -- --nocapture --ignored
//! ```
//! Forgetting it is caught rather than tolerated: an explicit arm asserts that
//! the device it asked for is the device it got.
//!
//! Rules the caller must keep, each of which has already voided a measurement in
//! this tier's history. The first three are enforced here; the last is not,
//! because no program can see it.
//!
//! - **Two runs per arm, minimum.** The published baseline ranges 318–349 s on
//!   identical code, so one run bounds nothing.
//! - **Never measure this repository.** Moving between arms edits files that are
//!   in the corpus, so the corpus changes under the measurement.
//! - **An arm measures the device it names.**
//! - **Measure `--release`.** A debug build embeds an order of magnitude slower,
//!   and the ratio between devices is not the release ratio. The summary prints
//!   the profile, so a debug run announces itself.
//!
//! `SCOUT_EXPERIMENT_RUNS` sets the repetition count (default 2, minimum 2), and
//! `SCOUT_EXPERIMENT_DEVICE` picks `auto`, `cpu`, or `metal`.

#![cfg(test)]

use crate::chunker::DeclarationChunker;
use scout_core::config::{ScoutConfig, SemanticConfig, SemanticDevice};
use scout_core::pool::WorkerPool;
use scout_retrieval::Chunker;
use scout_semantic::{SemanticEngine, SemanticLoad};
use std::path::{Path, PathBuf};
use std::time::Instant;

/// User + system CPU time for **every thread of this process**, in seconds.
///
/// Taken as a delta around one run, so other tests in the same binary and the
/// harness's own setup do not enter the number. `getrusage(RUSAGE_SELF)`
/// aggregates threads, which is what a parallel build needs — a per-thread
/// clock would report one worker's share as the whole cost.
#[cfg(unix)]
fn cpu_seconds() -> f64 {
    unsafe {
        let mut usage: libc::rusage = std::mem::zeroed();
        if libc::getrusage(libc::RUSAGE_SELF, &mut usage) != 0 {
            return f64::NAN;
        }
        let secs = |t: libc::timeval| t.tv_sec as f64 + t.tv_usec as f64 / 1e6;
        secs(usage.ru_utime) + secs(usage.ru_stime)
    }
}

/// Windows has no `getrusage`. The harness still reports wall clock there; a
/// number it cannot measure is reported as absent rather than as zero.
#[cfg(not(unix))]
fn cpu_seconds() -> f64 {
    f64::NAN
}

/// The workspace membership, by scout's own production rules — the same set the
/// lexical tier indexes, honouring `.gitignore`/`.ignore` and the corpus's own
/// config. A hand-written walk would admit machine-local files and make the run
/// unreproducible.
fn workspace_files(root: &Path) -> Vec<String> {
    let config = ScoutConfig::load(&root.join(".glider/scout/config.toml")).unwrap_or_default();
    scout_core::ignore_rules::workspace_files(root, &config).unwrap_or_default()
}

/// A digest of the exact corpus — **every path and every path's contents**.
///
/// Contents, not only names. A path-only digest cannot see a file being edited
/// under the measurement, and that is the failure it exists to prevent: two arms
/// of this experiment ran an hour apart against "the same" corpus, reported
/// matching digests, and embedded 3,689 and 3,690 chunks. One file had changed.
/// The difference was small enough to look like a device-dependent bug and cost
/// a re-run to exclude.
///
/// Reading the corpus twice per arm is cheap beside a build measured in minutes.
fn manifest(root: &Path, files: &[String]) -> String {
    use sha2::{Digest as _, Sha256};
    let mut hasher = Sha256::new();
    for f in files {
        hasher.update(f.as_bytes());
        hasher.update(b"\n");
        match std::fs::read(root.join(f)) {
            Ok(bytes) => hasher.update(Sha256::digest(&bytes)),
            // A path that does not read is itself a fact about the corpus, and a
            // stable one — it must change the digest rather than be skipped.
            Err(_) => hasher.update(b"<unreadable>"),
        }
    }
    hex::encode(hasher.finalize())[..12].to_string()
}

/// A digest of the store `dir` — every file's **contents**, in sorted name order.
///
/// Contents, not size. The store holds fixed-width int8 records, so two runs
/// whose vectors differ but whose record count matches serialize to exactly the
/// same byte length: a size check calls them identical and cannot see GPU
/// nondeterminism or a precision regression. That is the failure this harness
/// exists to detect, since it is what licenses comparing two devices.
///
/// Printing the digest also makes arms comparable across processes, which a size
/// never was — two arms agreeing on a digest is evidence the stores match, where
/// two arms agreeing on a length is only evidence they hold the same count.
fn store_digest(dir: &Path) -> String {
    use sha2::{Digest as _, Sha256};
    let mut files: Vec<PathBuf> = Vec::new();
    collect_files(dir, &mut files);
    files.sort();
    let mut hasher = Sha256::new();
    for f in &files {
        // The name travels with the bytes: a store that split the same content
        // across differently named files is a different store.
        hasher.update(f.file_name().map(|n| n.as_encoded_bytes()).unwrap_or(b""));
        match std::fs::read(f) {
            Ok(bytes) => hasher.update(Sha256::digest(&bytes)),
            Err(_) => hasher.update(b"<unreadable>"),
        }
    }
    hex::encode(hasher.finalize())[..12].to_string()
}

fn collect_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        match entry.metadata() {
            Ok(m) if m.is_dir() => collect_files(&path, out),
            Ok(_) => out.push(path),
            Err(_) => {}
        }
    }
}

/// The arm's device: what to configure, what to call it, and — for an explicit
/// arm — which resolved device it must actually get. `auto` asks for whatever is
/// best, so it demands nothing; `cpu` and `metal` name a device and must get it.
fn device_from_env() -> (SemanticDevice, &'static str, Option<&'static str>) {
    match std::env::var("SCOUT_EXPERIMENT_DEVICE").as_deref() {
        Ok("cpu") => (SemanticDevice::Cpu, "cpu", Some("cpu")),
        Ok("metal") => (SemanticDevice::Metal, "metal", Some("metal")),
        _ => (SemanticDevice::Auto, "auto", None),
    }
}

/// One run's numbers.
struct Run {
    wall: f64,
    cpu: f64,
    /// Seconds spent in `SemanticEngine::load`, reported apart from the build.
    load_wall: f64,
    files: usize,
    chunks: usize,
    /// Digest of the store's contents. See [`store_digest`] — not its size.
    store: String,
}

impl Run {
    /// Effective cores: CPU-seconds spent per second of wall clock. The
    /// statistic that separates "cheaper" from "wider" — a change that only
    /// raises this made nothing cheaper.
    fn cores(&self) -> f64 {
        if self.wall > 0.0 {
            self.cpu / self.wall
        } else {
            0.0
        }
    }
}

/// Embed `root` from nothing, once, and report what it cost.
///
/// The vectors directory is a fresh temporary directory, never the corpus's own
/// `.glider/scout/vectors/`. That guarantees a cold build (a surviving store
/// with its completion marker embeds nothing and would report a spectacular and
/// entirely false win) and it leaves the corpus untouched between arms.
fn one_run(
    root: &Path,
    model_dir: &str,
    device: SemanticDevice,
    expect: Option<&'static str>,
    files: &[String],
) -> Run {
    let vectors = tempfile::tempdir().expect("vectors tempdir");
    let cfg = SemanticConfig {
        enabled: true,
        model_path: Some(PathBuf::from(model_dir)),
        device,
        // Disable the embedding cache: this harness measures the cost of a *cold*
        // embed, and it runs more than once. With the cache on (the default now),
        // the first run would populate it and every later arm would replay cached
        // vectors — reporting cache assembly, not embedding.
        embed_cache_cap_bytes: 0,
        ..Default::default()
    };
    // The production chunker with no configured globs: the built-in low-signal
    // list alone, which is what an unconfigured repository embeds.
    let chunker = Box::new(DeclarationChunker::with_filter(
        cfg.chunk_size,
        cfg.chunk_overlap,
        &cfg.exclude_globs(),
        &cfg.include_globs(),
    ));
    let pool = WorkerPool::new(ScoutConfig::default().load.workers());

    // Loading is timed and reported apart from the build, never folded into it.
    // The two devices pay it differently: the CPU mmaps the weights and faults
    // pages in lazily *during* the build, while a GPU copies ~90 MB into its own
    // memory here. Folding it in would compare a build against a build-plus-
    // setup; hiding it would leave that asymmetry unstated. Both numbers are
    // printed, and the build number is the one the arms compare.
    let load_started = Instant::now();
    let engine = match SemanticEngine::load(root, &cfg, vectors.path(), chunker, pool) {
        SemanticLoad::Ready(e) => e,
        SemanticLoad::Disabled => panic!("the tier is disabled"),
        SemanticLoad::Unavailable(reason) => panic!("tier unavailable: {reason}"),
    };
    let load_wall = load_started.elapsed().as_secs_f64();
    let (resolved, note) = engine.device();

    // An arm must measure the device it claims to. `semantic.device` falls back
    // to the CPU when a build has no GPU backend or a machine refuses one — by
    // design, because the tier degrades rather than fails. That is right for a
    // server and wrong for an experiment: the summary would print "arm metal"
    // over CPU timings and the device comparison would be silently corrupt.
    //
    // The trap is real and near: a metal arm needs `--features metal`, and
    // forgetting it produces a plausible, wrong answer rather than an error.
    // `auto` asks for whatever is best, so whatever it resolves to is correct.
    // An explicit arm names a device and must get it.
    if let Some(want) = expect {
        assert_eq!(
            resolved,
            want,
            "asked for the {want} device and got {resolved}{} — an arm must measure what \
             it claims to. A metal arm needs `--features metal`.",
            note.map(|n| format!(" ({n})")).unwrap_or_default(),
        );
    }

    let cpu_before = cpu_seconds();
    let started = Instant::now();
    // The measurement reproduces the warmer's build, so it uses the
    // warmer's share.
    let report = engine.reconcile(files, &|| false, scout_core::pool::Work::Background);
    let wall = started.elapsed().as_secs_f64();
    let cpu = cpu_seconds() - cpu_before;
    engine.mark_warm();
    engine.flush_to_disk();

    println!(
        "  device={resolved} wall={wall:.1}s cpu={cpu:.0}s cores={:.1} load={load_wall:.1}s \
         files={} chunks={}",
        if wall > 0.0 { cpu / wall } else { 0.0 },
        report.embedded_files,
        report.embedded_chunks,
    );
    Run {
        wall,
        cpu,
        load_wall,
        files: report.embedded_files,
        chunks: report.embedded_chunks,
        store: store_digest(vectors.path()),
    }
}

/// What does padding cost at each batch granularity? — predicts a restructure
/// before anyone writes it.
///
/// Attention costs `rows × heads × width²`, where `width` is the longest row in
/// a batch. **Unbatched is the floor**: every row is its own batch, so `width` is
/// its own length and the total is `Σ len²`. Batching can therefore only *add*
/// attention work; it wins when the dispatches it saves cost more than the
/// padding it adds.
///
/// Measured on a whole build, batching lost: 190.7 s unbatched, 512.6 s batched
/// in caller order, 377.7 s batched length-sorted. The open question was whether
/// a cross-file pool — the Phase 3 restructure — would recover it, and that is a
/// day of work to answer by building it. This answers the arithmetic half in
/// seconds, so the restructure is only written if its ceiling clears the CPU.
#[test]
#[ignore = "opt-in: needs a provisioned model and a corpus root"]
fn what_padding_costs_at_each_batch_granularity() {
    let Ok(model_dir) = std::env::var("SCOUT_TEST_MODEL_DIR") else {
        eprintln!("skipping: set SCOUT_TEST_MODEL_DIR");
        return;
    };
    let root = std::env::var("SCOUT_EXPERIMENT_ROOT")
        .map(PathBuf::from)
        .expect("set SCOUT_EXPERIMENT_ROOT to a repository to measure");

    // The same truncation the embedder applies, or long chunks would be counted
    // at a width BERT never sees.
    let mut tokenizer =
        tokenizers::Tokenizer::from_file(Path::new(&model_dir).join("tokenizer.json"))
            .expect("tokenizer");
    tokenizer
        .with_truncation(Some(tokenizers::TruncationParams {
            max_length: 512,
            ..Default::default()
        }))
        .expect("truncation");
    tokenizer.with_padding(None);

    let chunker = DeclarationChunker::with_filter(40, 10, &[], &[]);
    let files = workspace_files(&root);

    // Token lengths, grouped as `embed_documents` actually receives them: one
    // call per file.
    let mut per_file: Vec<Vec<usize>> = Vec::new();
    for rel in &files {
        let Ok(bytes) = std::fs::read(root.join(rel)) else {
            continue;
        };
        let Some(chunks) = chunker.chunk(rel, &bytes) else {
            continue;
        };
        let texts: Vec<String> = chunks.iter().map(|c| c.text.clone()).collect();
        if texts.is_empty() {
            continue;
        }
        let Ok(encodings) = tokenizer.encode_batch(texts, true) else {
            continue;
        };
        per_file.push(encodings.iter().map(|e| e.get_ids().len().max(1)).collect());
    }

    let all: Vec<usize> = per_file.iter().flatten().copied().collect();
    let floor: u128 = all.iter().map(|&l| (l * l) as u128).sum();
    // The linear floor: total real token positions. At these sequence lengths the
    // feed-forward block dominates the encoder — it is O(positions × 384 × 1536)
    // against attention's O(heads × seq²), and at seq 200 that is ~236 MFLOP
    // against ~0.5 M score elements. So padding's *linear* cost is the one that
    // decides, and bounding batches on seq² alone optimizes the smaller term.
    let floor_linear: u128 = all.iter().map(|&l| l as u128).sum();

    // Group a length-ordered slice under the production budget and total its
    // `rows × width²`. `sorted` chooses whether neighbours are alike in length.
    let cost = |rows: &[usize], sorted: bool| -> BatchCost {
        let mut rows = rows.to_vec();
        if sorted {
            rows.sort_unstable_by_key(|&l| std::cmp::Reverse(l));
        }
        let (mut total, mut batches, mut start, mut positions) = (0u128, 0usize, 0usize, 0u128);
        while start < rows.len() {
            // Both branches must yield the batch's width **and** its end
            // together. Deriving the end from the width afterwards is wrong for
            // the unsorted arm: the scan stops because the *next* row would
            // widen the batch past the budget, so the width it settled on is the
            // width of the rows it accepted. Recomputing `BUDGET / width²` from
            // that smaller width re-admits the long row that stopped the scan and
            // charges it the short width, undercounting padding and dispatches.
            let (width, end) = if sorted {
                // Descending, so the first row is the longest that remains and
                // every row the budget admits after it is no wider.
                let width = rows[start];
                let per = (BUDGET / (HEADS * width * width)).max(1);
                (width, (start + per).min(rows.len()))
            } else {
                // Caller order: the batch is bounded by whatever its longest
                // member turns out to be, so both are found by scanning.
                let mut width = 0;
                let mut end = start;
                while end < rows.len() {
                    let candidate = width.max(rows[end]);
                    if end > start && (end - start + 1) * HEADS * candidate * candidate > BUDGET {
                        break;
                    }
                    width = candidate;
                    end += 1;
                }
                (width.max(1), end.max(start + 1))
            };
            total += ((end - start) * width * width) as u128;
            positions += ((end - start) * width) as u128;
            batches += 1;
            start = end;
        }
        (total, batches, positions)
    };

    let sum2 = |f: &dyn Fn(&[usize]) -> BatchCost| -> BatchCost {
        per_file
            .iter()
            .map(|r| f(r))
            .fold((0u128, 0usize, 0u128), |(t, b, p), (t2, b2, p2)| {
                (t + t2, b + b2, p + p2)
            })
    };

    let (file_caller, n_caller, pos_caller) = sum2(&|r| cost(r, false));
    let (file_sorted, n_sorted, pos_sorted) = sum2(&|r| cost(r, true));
    let (global_sorted, n_global, pos_global) = cost(&all, true);

    let quad = |v: u128| v as f64 / floor as f64;
    let lin = |v: u128| v as f64 / floor_linear as f64;
    println!("chunks {}, files {}", all.len(), per_file.len());
    println!("work relative to unbatched, which is the floor for both terms:");
    println!("  granularity                ffn(linear)  attn(seq^2)  dispatches");
    println!(
        "  unbatched                        1.00x        1.00x  {}",
        all.len()
    );
    println!(
        "  per-file, caller order           {:.2}x        {:.2}x  {n_caller}",
        lin(pos_caller),
        quad(file_caller)
    );
    println!(
        "  per-file, length-sorted          {:.2}x        {:.2}x  {n_sorted}",
        lin(pos_sorted),
        quad(file_sorted)
    );
    println!(
        "  GLOBAL,   length-sorted          {:.2}x        {:.2}x  {n_global}",
        lin(pos_global),
        quad(global_sorted)
    );
    println!(
        "\nPhase 3 (a cross-file pool) buys: ffn {:.2}x -> {:.2}x, \
         attn {:.2}x -> {:.2}x, dispatches {} -> {}",
        lin(pos_sorted),
        lin(pos_global),
        quad(file_sorted),
        quad(global_sorted),
        n_sorted,
        n_global
    );
    println!(
        "so its wall-clock ceiling is about the unbatched Metal time ({:.0}% of the \
         padding is gone), minus whatever {} fewer dispatches are worth",
        (1.0 - lin(pos_global)) * 100.0,
        n_sorted - n_global
    );
}

/// `num_attention_heads` and the score-tensor budget the embedder uses. Kept in
/// step with `scout-retrieval`'s constants by hand; a drift only skews the
/// prediction, never the build.
/// `(attention work, dispatches, padded token positions)` for one grouping.
type BatchCost = (u128, usize, u128);

const HEADS: usize = 12;
const BUDGET: usize = 32 * 1024 * 1024;

#[test]
#[ignore = "opt-in: needs a provisioned model and a corpus root"]
fn what_a_cold_build_costs() {
    let Ok(model_dir) = std::env::var("SCOUT_TEST_MODEL_DIR") else {
        eprintln!("skipping: set SCOUT_TEST_MODEL_DIR");
        return;
    };
    let root = std::env::var("SCOUT_EXPERIMENT_ROOT")
        .map(PathBuf::from)
        .expect("set SCOUT_EXPERIMENT_ROOT to a repository to measure");
    let root = root.canonicalize().unwrap_or(root);
    assert!(
        !root.join("crates/scout-server").is_dir(),
        "measure a repository other than this one: an arm that edits scout also edits the corpus"
    );
    let runs: usize = std::env::var("SCOUT_EXPERIMENT_RUNS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(2);
    // Two runs is the harness's own rule, so it is enforced rather than
    // suggested. One run bounds nothing — the published baseline ranges
    // 318–349 s on identical code — and worse, the store-stability check below
    // compares consecutive pairs, so a single run satisfies it *vacuously* and
    // the summary prints "identical across runs" having compared nothing.
    assert!(
        runs >= 2,
        "SCOUT_EXPERIMENT_RUNS must be at least 2; one run measures variance not at all \
         and passes the store-stability check without comparing anything"
    );
    let (device, device_name, expect) = device_from_env();

    let files = workspace_files(&root);
    assert!(!files.is_empty(), "the corpus is empty: {}", root.display());
    let before = manifest(&root, &files);
    println!(
        "corpus: {} files under {}, manifest {}",
        files.len(),
        root.display(),
        before
    );
    println!(
        "arm: device={device_name}, {runs} run(s), {} workers, {} profile",
        ScoutConfig::default().load.workers(),
        if cfg!(debug_assertions) {
            "DEBUG — not a measurement"
        } else {
            "release"
        }
    );

    let measured: Vec<Run> = (1..=runs)
        .map(|i| {
            println!("run {i}/{runs}:");
            one_run(&root, &model_dir, device, expect, &files)
        })
        .collect();

    // The corpus-did-not-move check. Identical input embedded identically must
    // produce an identical store; a difference means the tree changed under the
    // measurement, and every number above describes two different things.
    let stores: Vec<&str> = measured.iter().map(|r| r.store.as_str()).collect();
    let stable = stores.windows(2).all(|w| w[0] == w[1]);

    let mean = |f: &dyn Fn(&Run) -> f64| -> f64 {
        measured.iter().map(f).sum::<f64>() / measured.len() as f64
    };
    println!("\n=== arm {device_name} ===");
    println!(
        "wall  mean {:.1}s   range {:.1}-{:.1}s",
        mean(&|r| r.wall),
        measured.iter().map(|r| r.wall).fold(f64::MAX, f64::min),
        measured.iter().map(|r| r.wall).fold(0.0, f64::max),
    );
    println!(
        "cpu   mean {:.0}s   cores mean {:.1}",
        mean(&|r| r.cpu),
        mean(&|r| r.cores())
    );
    // Reported beside the build, never inside it. The devices pay this
    // differently — the CPU mmaps and faults pages in during the build, a GPU
    // copies ~90 MB into its own memory here — so comparing arms on the build
    // number alone would leave that asymmetry unstated.
    println!(
        "load  mean {:.1}s   (model onto the device; excluded from the build above)",
        mean(&|r| r.load_wall)
    );
    println!(
        "built {} files, {} chunks, store {} ({})",
        measured[0].files,
        measured[0].chunks,
        measured[0].store,
        if stable {
            "identical across runs"
        } else {
            "CHANGED ACROSS RUNS — the corpus moved, discard this arm"
        }
    );
    assert!(
        stable,
        "the store contents changed between runs, so something moved: {stores:?}"
    );

    // Re-read the corpus after the arm. A file edited while the arm ran changes
    // what was measured, and the store-size check above cannot see it — that
    // check compares an arm's runs against each other, so a corpus that moved
    // before the arm started is stable and wrong.
    let after = manifest(&root, &workspace_files(&root));
    assert_eq!(
        before, after,
        "the corpus changed while this arm ran — discard it and measure again"
    );
    println!("manifest {after} unchanged across the arm");
    println!(
        "compare arms on both digests: the corpus digest says they measured the same tree, \n\
         and the store digest says they produced the same vectors"
    );
}
