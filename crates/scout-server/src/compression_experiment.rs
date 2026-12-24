//! Why are semantic scores compressed? — an opt-in measurement, not a gate.
//!
//! Measured on this repository, a near-verbatim quotation of a sentence scored
//! **0.592** against the section that contains it, while an unrelated section
//! scored 0.612. Chunk boundaries were ruled out first: the store holds that
//! section as exactly one chunk. Three causes remain, and this separates them
//! by running the same corpus through three readouts:
//!
//! - **f32 CLS** — the model's own discrimination, with nothing else in the way
//! - **int8 CLS** — what `FlatIndex` actually stores, so the difference from the
//!   arm above is the price of quantization
//! - **f32 mean** — whether reading the `[CLS]` token is the wrong readout
//!
//! Two further arms ask a different question: whether the tier is missing a
//! *mechanism* rather than model capacity. The failure below is a near-verbatim
//! quotation, which lexical retrieval answers trivially and the dense leg ranks
//! nowhere — and scout has no relevance-ranked lexical retrieval (fff is
//! subsequence matching; strict search is unranked grep).
//!
//! - **bm25** — a lexical leg over the same chunks, alone
//! - **rrf** — reciprocal-rank fusion of that leg with the stored int8 vectors
//!
//! Read the fused arms on **top-1 and paired flips only**. Their scores are
//! neither cosines nor each other's, so margin and spread do not compare across
//! scales; conflating them is the same error as reading two stores as identical
//! because their byte counts matched.
//!
//! The trial is self-retrieval, which labels itself and so gives hundreds of
//! cases instead of three anecdotes: chunk a corpus, use each chunk's own first
//! prose sentence as a query, and ask whether that chunk comes back first. That
//! is precisely the near-verbatim case that failed.
//!
//! Aggregates hide the case that prompted this, because a chunk's *first*
//! sentence is rarely the sentence someone quotes. [`PROBES`] carries the
//! failure itself — its own query, its own target — through all three arms and
//! reports it beside the aggregate.
//!
//! Run it (a unit-test module in the `scout` binary, not a `tests/` target):
//! ```text
//! SCOUT_TEST_MODEL_DIR=~/.glidermcp/models/snowflake-arctic-embed-xs \
//! SCOUT_EXPERIMENT_ROOT=/path/to/repo \
//!   cargo test -p scout-server --bin scout where_the_score_compression \
//!     -- --nocapture --ignored
//! ```

#![cfg(test)]

use crate::chunker::DeclarationChunker;
use scout_retrieval::{CandleEmbedder, Chunker, Pooling, SparseIndex, content_hash};
use std::path::{Path, PathBuf};

/// Quantization as `FlatIndex` does it: `i8 = round(v * 127)`, cosine read back
/// as `dot_i32 / 127²`. Reproduced rather than imported so the arm measures the
/// stored representation even if the index's internals move.
const SCALE: f32 = 127.0;

fn quantize(v: &[f32]) -> Vec<i8> {
    v.iter()
        .map(|&x| (x * SCALE).round().clamp(-SCALE, SCALE) as i8)
        .collect()
}

fn cosine_i8(a: &[i8], b: &[i8]) -> f32 {
    let dot: i32 = a.iter().zip(b).map(|(&x, &y)| x as i32 * y as i32).sum();
    dot as f32 / (SCALE * SCALE)
}

fn cosine_f32(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

/// The markdown files under `root`, discovered **by scout's own production
/// rules** — the same `workspace_files` the lexical tier indexes with, honouring
/// `.gitignore`/`.ignore` and the workspace config.
///
/// A hand-written walk was wrong twice over. It admitted every `.md` in the
/// working tree, so machine-local files entered the corpus silently: the run
/// behind the first published numbers included an untracked scratch file and a
/// gitignored `dist/` build artifact, and a fresh checkout could not reproduce
/// them. And `Path::is_dir` follows symlinks, so a link to an ancestor would
/// walk the same tree until an I/O limit stopped it.
///
/// Discovery is not the same as reproducibility, though — an untracked,
/// un-ignored file is genuinely part of what scout indexes. So the caller also
/// prints [`manifest`], and a run that disagrees says so instead of quietly
/// measuring something else.
fn markdown_files(root: &Path) -> Vec<String> {
    let config = scout_core::config::ScoutConfig::load(&root.join(".glider/scout/config.toml"))
        .unwrap_or_default();
    scout_core::ignore_rules::workspace_files(root, &config)
        .unwrap_or_default()
        .into_iter()
        .filter(|p| p.ends_with(".md"))
        .collect()
}

/// A short digest of the exact corpus, so a published number names the file set
/// that produced it and a divergent checkout is visible at a glance —
/// every path **and every path's contents**.
///
/// Contents, not only names. A name-only digest cannot see a file edited under
/// the measurement, and two runs over an identical path list with different
/// bytes report the same digest — agreement the harness never verified. That
/// defect cost a re-run of the Metal build measurement, where two arms an hour
/// apart matched on a name-only digest and embedded different content.
///
/// Reading the corpus twice is nothing beside embedding it once.
fn manifest(root: &Path, files: &[String]) -> String {
    use sha2::{Digest as _, Sha256};
    let mut h = Sha256::new();
    for f in files {
        h.update(f.as_bytes());
        h.update(b"\n");
        match std::fs::read(root.join(f)) {
            Ok(bytes) => h.update(Sha256::digest(&bytes)),
            // A path that will not read is a stable fact about the corpus, so it
            // must change the digest rather than be skipped.
            Err(_) => h.update(b"<unreadable>"),
        }
    }
    hex::encode(h.finalize())[..12].to_string()
}

/// The first sentence of a chunk's *prose* — the part a person would quote —
/// skipping headings, tables, list markers, and **the contents of a code fence,
/// not merely its delimiters**. A fence holds text copied verbatim from the
/// target: rare literal tokens make self-retrieval trivially easy, so admitting
/// them would inflate the top-1 rate that this experiment then uses to argue
/// the median case is healthy. `None` when what is left is too thin to quote.
fn first_sentence(text: &str) -> Option<String> {
    let mut prose_lines: Vec<&str> = Vec::new();
    let mut fenced = false;
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with("```") || t.starts_with("~~~") {
            fenced = !fenced;
            continue;
        }
        if fenced || t.is_empty() {
            continue;
        }
        // Indented code blocks are fence-free but just as verbatim.
        if line.starts_with("    ") || line.starts_with('\t') {
            continue;
        }
        if t.starts_with('#') || t.starts_with('|') || t.starts_with('-') || t.starts_with('>') {
            continue;
        }
        prose_lines.push(t);
    }
    let prose = prose_lines.join(" ");
    let end = prose.find(". ").map(|i| i + 1).unwrap_or(prose.len());
    let sentence = prose[..end].trim();
    (sentence.split_whitespace().count() >= 8).then(|| sentence.to_string())
}

struct Arm {
    name: &'static str,
    /// Per trial, in trial order: did the target win? Kept per-trial rather
    /// than as a running count because the arms are compared **paired** — two
    /// arms can agree on the total while disagreeing on which trials they won,
    /// and a difference of totals reports that as no disagreement at all.
    wins: Vec<bool>,
    /// Target score minus the best distractor's. Negative means the wrong
    /// chunk won.
    margins: Vec<f32>,
    /// Top-1 minus top-5 over the ranked list — the spread a caller sees.
    spreads: Vec<f32>,
}

impl Arm {
    fn new(name: &'static str) -> Self {
        Arm {
            name,
            wins: Vec::new(),
            margins: Vec::new(),
            spreads: Vec::new(),
        }
    }

    fn top1(&self) -> usize {
        self.wins.iter().filter(|w| **w).count()
    }

    fn report(&self, trials: usize) {
        let mean = |v: &[f32]| v.iter().sum::<f32>() / v.len().max(1) as f32;
        let mut sorted = self.margins.clone();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let p10 = sorted.get(sorted.len() / 10).copied().unwrap_or(0.0);
        println!(
            "{:<10} top1 {:>3}/{:<3} ({:>5.1}%)   margin mean {:+.4}  p10 {:+.4}   spread(1-5) {:.4}",
            self.name,
            self.top1(),
            trials,
            100.0 * self.top1() as f32 / trials.max(1) as f32,
            mean(&self.margins),
            p10,
            mean(&self.spreads),
        );
    }
}

/// BM25 over the chunk texts, using the **shipped** index rather than a copy.
///
/// A harness that reimplements what it measures can drift from it silently, and
/// then the arm no longer describes the thing that ships. `SparseIndex` is the
/// production lexical leg; the payload is the document's index so a ranked
/// result maps straight back into the score vector every arm here works in.
fn sparse_index(texts: &[String]) -> SparseIndex<usize> {
    let mut ix = SparseIndex::new("experiment");
    for (i, t) in texts.iter().enumerate() {
        ix.upsert(i.to_string(), t, content_hash(t.as_bytes()), i);
    }
    ix
}

/// The lexical leg's answer: a score per document, and the **rank order the
/// index itself returned**.
///
/// Both come from one `search` call because reconstructing either from the
/// other is where the harness drifts from production. `SparseIndex::search`
/// breaks equal BM25 scores by record id; re-sorting a score vector here would
/// break them by document index instead, and equal scores are common — same
/// term frequency, same document length. That would hand the experiment
/// different RRF contributions from the ones that ship.
///
/// A document the query never reached has score zero and rank `None`, exactly
/// as `engine::fuse` treats it.
fn sparse_answer(ix: &SparseIndex<usize>, query: &str, n: usize) -> (Vec<f32>, Vec<Option<usize>>) {
    let mut scores = vec![0.0f32; n];
    let mut ranks = vec![None; n];
    for (position, (score, &doc)) in ix.search(query, n).into_iter().enumerate() {
        scores[doc] = score;
        ranks[doc] = Some(position);
    }
    (scores, ranks)
}

/// Positions of each document in one leg's ranking, best first.
fn ranks_of(scores: &[f32]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..scores.len()).collect();
    order.sort_by(|&a, &b| {
        scores[b]
            .partial_cmp(&scores[a])
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let mut rank = vec![0usize; scores.len()];
    for (position, &doc) in order.iter().enumerate() {
        rank[doc] = position;
    }
    rank
}

/// Reciprocal rank fusion of two legs.
///
/// RRF is the right fusion precisely because cosine and BM25 are **not on
/// comparable scales**: it reads only each leg's ordering, so neither needs
/// normalizing and neither can dominate by having larger numbers. `k = 60` is
/// the value the original paper settled on and the field kept.
///
/// The tail is harmless rather than excluded: a document no query term reaches
/// scores 0 in BM25 and lands mid-pack, contributing about 1/560 against a
/// leading document's 1/61, so the dense leg decides it.
const RRF_K: f32 = 60.0;

fn rrf(dense: &[f32], sparse_ranks: &[Option<usize>]) -> Vec<f32> {
    let dr = ranks_of(dense);
    let sr = sparse_ranks;
    (0..dense.len())
        .map(|i| {
            let mut score = 1.0 / (RRF_K + dr[i] as f32);
            if let Some(rank) = sr[i] {
                score += 1.0 / (RRF_K + rank as f32);
            }
            score
        })
        .collect()
}

/// One arm's scores for `query` over `docs`, in `docs` order.
fn rank(docs: &[Vec<f32>], query: &[f32], quantized: bool) -> Vec<f32> {
    if quantized {
        let qq = quantize(query);
        docs.iter().map(|d| cosine_i8(&qq, &quantize(d))).collect()
    } else {
        docs.iter().map(|d| cosine_f32(query, d)).collect()
    }
}

/// The target's margin over the best distractor, given a scored pool. Negative
/// means the wrong chunk won.
fn margin_over_best_other(scores: &[f32], target: usize) -> f32 {
    let best_other = scores
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != target)
        .map(|(_, s)| *s)
        .fold(f32::MIN, f32::max);
    scores[target] - best_other
}

/// Record one trial from an already-scored pool.
///
/// Split out so an arm can be fed any scoring scheme, not only a cosine — BM25
/// and RRF produce their own scales and go through exactly this path.
fn score_from(arm: &mut Arm, scores: &[f32], target: usize) {
    let margin = margin_over_best_other(scores, target);
    arm.wins.push(margin > 0.0);
    arm.margins.push(margin);

    let mut ranked = scores.to_vec();
    ranked.sort_by(|a, b| b.partial_cmp(a).unwrap_or(std::cmp::Ordering::Equal));
    if ranked.len() >= 5 {
        arm.spreads.push(ranked[0] - ranked[4]);
    }
}

/// Rank `query` against `docs`, record whether `target` won and by how much.
fn score(arm: &mut Arm, docs: &[Vec<f32>], query: &[f32], target: usize, quantized: bool) {
    score_from(arm, &rank(docs, query, quantized), target);
}

/// Trials where two arms disagree about whether the target won, counted
/// **per trial and in both directions**.
///
/// The measurement this replaces was `a.top1.abs_diff(b.top1)`, which is a
/// difference of totals: one trial going win → loss while another goes
/// loss → win leaves both totals equal, and the difference reports zero flips
/// for two flipped ranks. The published claim that quantization "flips zero
/// ranks in 200 trials" rested on exactly that, so it was a claim the code
/// could not make.
fn paired_flips(a: &Arm, b: &Arm) -> (usize, usize) {
    let mut a_only = 0; // a won, b lost
    let mut b_only = 0; // b won, a lost
    for (&aw, &bw) in a.wins.iter().zip(&b.wins) {
        match (aw, bw) {
            (true, false) => a_only += 1,
            (false, true) => b_only += 1,
            _ => {}
        }
    }
    (a_only, b_only)
}

/// A named failure, carried through every arm as its own trial.
///
/// Self-retrieval quotes a chunk's *first* sentence, and the sentence a person
/// actually quoted is usually somewhere else in the chunk — so the aggregate
/// can be entirely silent about the case the experiment exists to explain. A
/// probe pins that case: its real query, and the chunk that should answer it.
/// Probes are resolved against whatever corpus is being measured and skipped,
/// with a line saying so, when the file is not there.
struct Probe {
    name: &'static str,
    query: &'static str,
    /// The file that should answer, and a literal held by the answering chunk —
    /// together they identify the target without pinning a line range that
    /// re-chunking would move.
    file_suffix: &'static str,
    contains: &'static str,
}

/// The named cases, and the only part of this experiment free of the
/// self-retrieval bias.
///
/// **Why they carry the weight.** A trial's query is the target chunk's own
/// first sentence, so every trial has guaranteed term overlap with its answer —
/// exactly the condition lexical retrieval wins under. The aggregate therefore
/// flatters any lexical arm and cannot say how one behaves on a paraphrase,
/// which is what a person actually types. Every probe below is a question
/// written from what a document *means*, against an answer identified
/// independently, so a lexical arm gets no free overlap.
///
/// The first two are a controlled pair: **the same target chunk**, asked once
/// near-verbatim and once as a paraphrase. The difference between those two
/// rows is the difference between quoting and asking, with everything else held
/// still.
const PROBES: &[Probe] = &[
    Probe {
        name: "adr-006 re-embed cost, quoted near-verbatim",
        // Roadmap defect 1: it scored the section holding the sentence at 0.592,
        // behind an unrelated section at 0.612.
        query: "the persisted store version pins the chunker scheme so upgrading re-embeds each provisioned repo once",
        // A bare filename, so the probe resolves whether the corpus root is the
        // repository or `docs/` — the two roots this is run against.
        file_suffix: "adr-006-scout-semantic-stack.md",
        contains: "re-embeds each provisioned repo",
    },
    Probe {
        // The same answer, asked as a question. This is the form roadmap N1
        // actually recorded as failing, and it shares no distinctive term with
        // the target beyond "chunking scheme".
        name: "adr-006 re-embed cost, asked as a question",
        query: "how do we avoid embedding the whole repo twice when the chunking scheme changes",
        file_suffix: "adr-006-scout-semantic-stack.md",
        contains: "re-embeds each provisioned repo",
    },
    Probe {
        name: "why batching the forward pass lost",
        query: "was it quicker to embed many chunks together in one pass or one at a time",
        file_suffix: "semantic-performance.md",
        contains: "429 s against 342 s",
    },
    // A corpus that knows nothing about scout, so a gain here is not a
    // property of this repository's prose.
    Probe {
        name: "langfuse: grouping writes so they all land or none do",
        query: "how should several database writes be grouped so that they all succeed or all roll back",
        file_suffix: "database-patterns.md",
        contains: "interactive transactions",
    },
];

fn gcd(a: usize, b: usize) -> usize {
    if b == 0 { a } else { gcd(b, a % b) }
}

/// Cosine of `q` against the sub-pool `idx` selects from `docs`, in `idx` order.
fn scores_f32(docs: &[Vec<f32>], q: &[f32], idx: &[usize]) -> Vec<f32> {
    idx.iter().map(|&i| cosine_f32(q, &docs[i])).collect()
}

fn scores_i8(docs_q: &[Vec<i8>], q: &[i8], idx: &[usize]) -> Vec<f32> {
    idx.iter().map(|&i| cosine_i8(q, &docs_q[i])).collect()
}

/// Does the f32-vs-int8 comparison depend on how many distractors there are?
///
/// The measured pool is a few hundred chunks; a real store holds tens of
/// thousands. More distractors mean more chances of a close competitor, which
/// is precisely where quantization noise could flip a rank — so "the comparison
/// does not depend on the pool size" is a claim, and it was published as one.
/// Ranking every trial against a growing pool measures the trend that is
/// available without embedding a larger corpus. It bounds nothing above the
/// pool actually measured, and the readout says so.
fn pool_sweep(docs: &[Vec<f32>], queries: &[Vec<f32>], targets: &[usize]) {
    let len = docs.len();
    let docs_q: Vec<Vec<i8>> = docs.iter().map(|d| quantize(d)).collect();
    let queries_q: Vec<Vec<i8>> = queries.iter().map(|q| quantize(q)).collect();

    // A full-cycle stride, so a prefix of the rotation is spread over the whole
    // corpus. Consecutive indices would be the target file's own neighbouring
    // chunks — its hardest distractors, and not a sample of anything.
    let stride = ((len / 3).max(1)..len)
        .find(|s| gcd(*s, len) == 1)
        .unwrap_or(1);

    println!("\n--- does the f32/int8 comparison hold as the pool grows? ---");
    println!(
        "{:>6}  {:>9}  {:>9}   paired flips (f32 only / int8 only)",
        "pool", "f32 top1", "int8 top1"
    );
    let mut sizes: Vec<usize> = [25usize, 50, 100, 200]
        .into_iter()
        .filter(|n| *n < len)
        .collect();
    sizes.push(len);
    for n in sizes {
        let (mut fw_total, mut iw_total, mut f_only, mut i_only) = (0usize, 0usize, 0usize, 0usize);
        for (t, &target) in targets.iter().enumerate() {
            // Target at position 0, then the rotation — so the target is always
            // in the pool and the margin is always taken against index 0.
            let idx: Vec<usize> = (0..n).map(|k| (target + k * stride) % len).collect();
            let fw = margin_over_best_other(&scores_f32(docs, &queries[t], &idx), 0) > 0.0;
            let iw = margin_over_best_other(&scores_i8(&docs_q, &queries_q[t], &idx), 0) > 0.0;
            fw_total += fw as usize;
            iw_total += iw as usize;
            match (fw, iw) {
                (true, false) => f_only += 1,
                (false, true) => i_only += 1,
                _ => {}
            }
        }
        let pct = |w: usize| 100.0 * w as f32 / targets.len().max(1) as f32;
        println!(
            "{n:>6}  {:>8.1}%  {:>8.1}%   {f_only} / {i_only}",
            pct(fw_total),
            pct(iw_total)
        );
    }
}

/// One probe through one arm: where the target actually landed, and what beat
/// it. A win/lose bit is too coarse for a case picked because it lost.
fn report_probe(arm: &str, scores: &[f32], target: usize, texts: &[String]) {
    let mut order: Vec<usize> = (0..scores.len()).collect();
    order.sort_by(|&a, &b| scores[b].partial_cmp(&scores[a]).unwrap());
    let rank = order
        .iter()
        .position(|&i| i == target)
        .unwrap_or(usize::MAX);
    let winner = order[0];
    let head = |i: usize| {
        texts[i]
            .lines()
            .next()
            .unwrap_or("")
            .trim()
            .chars()
            .take(52)
            .collect::<String>()
    };
    println!(
        "  {arm:<9} target scores {:.4} at rank {}   winner {:.4} {:?}",
        scores[target],
        rank + 1,
        scores[winner],
        head(winner)
    );
}

#[test]
#[ignore = "opt-in: needs a provisioned model and a corpus root"]
fn where_the_score_compression_comes_from() {
    let Ok(model_dir) = std::env::var("SCOUT_TEST_MODEL_DIR") else {
        eprintln!("skipping: set SCOUT_TEST_MODEL_DIR");
        return;
    };
    let root = std::env::var("SCOUT_EXPERIMENT_ROOT")
        .map(PathBuf::from)
        .expect("set SCOUT_EXPERIMENT_ROOT to a repository to measure");

    // Deliberately the CPU, whatever this build supports. The arms below compare
    // readouts and quantization against each other, so every run must produce the
    // same vectors; a GPU build measuring on the GPU would silently change the
    // baseline between two runs of "the same" experiment. The devices agree to
    // cos > 0.9999 (`embed.rs`), so pinning the CPU costs no fidelity here.
    let embedder = CandleEmbedder::load(Path::new(&model_dir)).expect("load model");
    // No configured globs: the built-in low-signal list alone, which is what an
    // unconfigured repository embeds. The arms compare readouts over one set of
    // boundaries, so the chunker has to be the production one.
    let chunker = DeclarationChunker::with_filter(40, 10, &[], &[]);

    let files = markdown_files(&root);
    println!(
        "corpus: {} markdown files under {}, manifest {}",
        files.len(),
        root.display(),
        manifest(&root, &files)
    );

    // Chunk, then keep the chunks that carry a quotable sentence.
    let mut texts: Vec<String> = Vec::new();
    let mut chunk_paths: Vec<String> = Vec::new();
    let mut queries: Vec<String> = Vec::new();
    let mut targets: Vec<usize> = Vec::new();
    for rel in &files {
        let Ok(bytes) = std::fs::read(root.join(rel)) else {
            continue;
        };
        let Some(chunks) = chunker.chunk(rel, &bytes) else {
            continue;
        };
        for c in chunks {
            let index = texts.len();
            let sentence = first_sentence(&c.text);
            texts.push(c.text);
            chunk_paths.push(rel.clone());
            if let Some(s) = sentence {
                queries.push(s);
                targets.push(index);
            }
        }
    }
    println!("{} chunks, {} quotable trials", texts.len(), queries.len());
    assert!(queries.len() >= 20, "corpus too small to conclude anything");

    // Resolve the named failures against this corpus, before embedding, so a
    // probe that no longer matches is reported as skipped rather than silently
    // dropped — the whole point is that it is not left out.
    let probes: Vec<(&Probe, usize)> = PROBES
        .iter()
        .filter_map(|p| {
            let hit = (0..texts.len()).find(|&i| {
                chunk_paths[i].ends_with(p.file_suffix) && texts[i].contains(p.contains)
            });
            match hit {
                Some(i) => Some((p, i)),
                None => {
                    println!("probe SKIPPED (not in this corpus): {}", p.name);
                    None
                }
            }
        })
        .collect();

    // One forward pass per readout, over every chunk and every query.
    let embed_all = |ts: &[String], pooling, query: bool| -> Vec<Vec<f32>> {
        ts.iter()
            .map(|t| {
                if query {
                    embedder
                        .embed_query_pooled(t, pooling)
                        .expect("embed query")
                } else {
                    embedder.embed_pooled(t, pooling).expect("embed doc")
                }
            })
            .collect()
    };
    println!("embedding (this takes a few minutes)…");
    let docs_cls = embed_all(&texts, Pooling::Cls, false);
    let qs_cls = embed_all(&queries, Pooling::Cls, true);
    let docs_mean = embed_all(&texts, Pooling::Mean, false);
    let qs_mean = embed_all(&queries, Pooling::Mean, true);

    // The lexical leg. Built over the same chunk texts the dense leg embeds, so
    // fusing the two is a join on the document index rather than a
    // reconciliation of two different notions of "a result".
    let bm25 = sparse_index(&texts);

    let mut f32_cls = Arm::new("f32-cls");
    let mut int8_cls = Arm::new("int8-cls");
    let mut f32_mean = Arm::new("f32-mean");
    let mut bm25_arm = Arm::new("bm25");
    let mut rrf_arm = Arm::new("rrf");
    for (i, &target) in targets.iter().enumerate() {
        score(&mut f32_cls, &docs_cls, &qs_cls[i], target, false);
        score(&mut int8_cls, &docs_cls, &qs_cls[i], target, true);
        score(&mut f32_mean, &docs_mean, &qs_mean[i], target, false);

        // The fused arm reuses the *stored* representation, int8 CLS, because
        // that is what a shipped hybrid would fuse — not the f32 vectors, which
        // nothing at query time ever sees.
        let dense = rank(&docs_cls, &qs_cls[i], true);
        let (sparse, sparse_ranks) = sparse_answer(&bm25, &queries[i], texts.len());
        score_from(&mut bm25_arm, &sparse, target);
        score_from(&mut rrf_arm, &rrf(&dense, &sparse_ranks), target);
    }

    println!("\n--- self-retrieval over {} trials ---", targets.len());
    for arm in [&f32_cls, &int8_cls, &f32_mean, &bm25_arm, &rrf_arm] {
        arm.report(targets.len());
    }
    println!(
        "  NOTE: top1 is comparable across every arm. margin and spread are score\n  \
         differences, so they are comparable only among arms on one scale — the three\n  \
         cosine arms among themselves. BM25 and RRF scores are neither cosines nor each\n  \
         other's, so read those two on top1 and paired flips alone."
    );

    // The quantization price, paired per trial: same vectors, same queries.
    let paired: Vec<f32> = f32_cls
        .margins
        .iter()
        .zip(&int8_cls.margins)
        .map(|(a, b)| (a - b).abs())
        .collect();
    let mean_shift = paired.iter().sum::<f32>() / paired.len().max(1) as f32;
    let worst = paired.iter().cloned().fold(0.0f32, f32::max);
    println!(
        "\nint8 vs f32, same pairs: margin moves by {mean_shift:.4} on average, {worst:.4} at worst"
    );
    let (f_only, i_only) = paired_flips(&f32_cls, &int8_cls);
    println!(
        "rank flips caused by quantization, counted per trial: \
         {} (f32 won and int8 lost: {f_only}; int8 won and f32 lost: {i_only})",
        f_only + i_only
    );
    let (c_only, m_only) = paired_flips(&f32_cls, &f32_mean);
    println!(
        "rank flips caused by mean pooling, counted per trial: \
         {} (CLS won and mean lost: {c_only}; mean won and CLS lost: {m_only})",
        c_only + m_only
    );

    // What fusion is worth, paired against the arm that actually ships (int8
    // CLS). Paired, because two arms can tie on the total while disagreeing on
    // which trials they won — the reason `paired_flips` exists at all.
    let (dense_only, fused_only) = paired_flips(&int8_cls, &rrf_arm);
    println!(
        "\nrrf vs the shipped int8-cls arm, counted per trial: \
         {fused_only} trials fusion wins and dense loses, \
         {dense_only} trials dense wins and fusion loses"
    );
    let (dense_only, sparse_only) = paired_flips(&int8_cls, &bm25_arm);
    println!(
        "bm25 alone vs int8-cls: {sparse_only} lexical-only wins, {dense_only} dense-only wins"
    );

    pool_sweep(&docs_cls, &qs_cls, &targets);

    // The named failures, through the same three arms. The aggregate above is
    // about the median case; this is about the case that prompted the work.
    for (probe, target) in &probes {
        println!("\n--- probe: {} ---", probe.name);
        println!("  query: {:?}", probe.query);
        println!("  target: {} chunk {}", chunk_paths[*target], target);
        let q_cls = embedder
            .embed_query_pooled(probe.query, Pooling::Cls)
            .expect("embed probe");
        let q_mean = embedder
            .embed_query_pooled(probe.query, Pooling::Mean)
            .expect("embed probe");
        report_probe("f32-cls", &rank(&docs_cls, &q_cls, false), *target, &texts);
        let dense = rank(&docs_cls, &q_cls, true);
        report_probe("int8-cls", &dense, *target, &texts);
        report_probe(
            "f32-mean",
            &rank(&docs_mean, &q_mean, false),
            *target,
            &texts,
        );
        // The two new arms on the case the aggregate cannot see. This probe is
        // the whole reason the experiment exists, so it is the headline: a
        // near-verbatim quote that the dense leg ranks nowhere.
        let (sparse, sparse_ranks) = sparse_answer(&bm25, probe.query, texts.len());
        report_probe("bm25", &sparse, *target, &texts);
        report_probe("rrf", &rrf(&dense, &sparse_ranks), *target, &texts);
    }
}

// The whole module is already `#![cfg(test)]`; these guard the experiment's own
// helpers and need no model, so they run in the ordinary suite.
mod tests {
    use super::*;

    #[test]
    fn a_query_is_prose_not_the_code_the_chunk_quotes() {
        // The defect: filtering only the ``` delimiter left the fenced body in,
        // so a section opening with a config block generated that block as its
        // "sentence" — verbatim rare tokens, and a self-retrieval that cannot
        // fail. Both fenced and indented forms have to go.
        let chunk = "## Configuration\n\n```json\n{ \"semanticExclude\": [\"vendor/**\"], \"topK\": 20 }\n```\n\nThe filter admits a path when an include glob matches it first.\n";
        let s = first_sentence(chunk).expect("prose after the fence");
        assert!(
            !s.contains("semanticExclude"),
            "fenced body leaked in: {s:?}"
        );
        assert!(s.starts_with("The filter admits a path"), "{s:?}");
    }

    // The tokenizer and BM25 themselves are tested in `scout-retrieval::sparse`,
    // where they live. This module tests only what it adds: the fusion.

    #[test]
    fn only_documents_the_index_returned_get_a_lexical_contribution() {
        // The experiment must fuse exactly as `engine::fuse` does, which adds a
        // lexical term only for chunks `SparseIndex::search` returned. Ranks now
        // come from that call rather than being rebuilt from a score vector —
        // rebuilding broke ties by document index where the index breaks them by
        // record id, so equal BM25 scores fused differently here than in
        // production.
        let dense = vec![0.5, 0.5];
        let fused = rrf(&dense, &[None, Some(0)]);
        assert!(fused[1] > fused[0], "only the lexical hit gains: {fused:?}");

        // With no lexical hit at all, fusion preserves the dense *order*. Not
        // the dense scores: RRF is rank-derived, so two documents the dense leg
        // scores alike still take distinct ranks and distinct fused values.
        let untouched = rrf(&[0.9, 0.1], &[None, None]);
        assert!(
            untouched[0] > untouched[1],
            "dense order survives: {untouched:?}"
        );
    }

    #[test]
    fn rrf_lets_either_leg_rescue_a_document_the_other_buries() {
        // Three documents. Dense ranks doc 2 last; the lexical leg ranks it
        // first. Fusion must lift it above the document both legs rank middling.
        let dense = vec![0.9, 0.5, 0.1];
        let fused = rrf(&dense, &[None, Some(1), Some(0)]);
        assert!(
            fused[2] > fused[1],
            "a top lexical hit outranks a middling one in both legs: {fused:?}"
        );
        // And a document both legs like still beats one only a single leg likes.
        let agree = rrf(&[0.9, 0.1], &[Some(0), Some(1)]);
        assert!(agree[0] > agree[1]);
    }

    #[test]
    fn a_difference_of_totals_is_not_a_count_of_flips() {
        // Why `paired_flips` exists: two arms that tie on the total can still
        // disagree on which trials they won. `abs_diff` on the totals reports
        // that as zero flips, which is what the published claim rested on.
        let mut a = Arm::new("a");
        let mut b = Arm::new("b");
        a.wins = vec![true, false, true];
        b.wins = vec![false, true, true];
        assert_eq!(a.top1(), b.top1(), "the totals agree");
        assert_eq!(
            a.top1().abs_diff(b.top1()),
            0,
            "so a difference sees nothing"
        );
        assert_eq!(paired_flips(&a, &b), (1, 1), "but two trials flipped");
    }

    #[test]
    fn the_pool_sweep_stride_visits_every_chunk() {
        // A stride sharing a factor with the corpus size would cycle through a
        // subset, so the largest "pool" would silently hold duplicates and rank
        // against fewer distractors than it claims.
        for len in [7usize, 100, 378, 1024] {
            let stride = ((len / 3).max(1)..len)
                .find(|s| gcd(*s, len) == 1)
                .unwrap_or(1);
            let visited: std::collections::HashSet<usize> =
                (0..len).map(|k| (k * stride) % len).collect();
            assert_eq!(
                visited.len(),
                len,
                "len {len} stride {stride} misses chunks"
            );
        }
    }
}
