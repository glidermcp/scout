# Semantic tier performance

> Historical document from the time of development. Scout is frozen. Some documents and products that this text names are not part of this repository.

What the embedding tier costs, what has been tried, and what is left. A design spec in the sense the others here are: rules with the evidence that produced them, so it doubles as the thing to argue against.

The roadmap says what is next. This says what holds, so it survives the roadmap being rewritten.

Everything below was measured on one machine (32 cores, Windows) between 2026-07-27 and 2026-07-30, with one harness, in the sessions that produced it. Where a number is one run it says so.

## The rule

> **A performance claim about this tier needs a whole-system number from a real repository. A benchmark of one phase is a hypothesis.**

The rule exists because breaking it produced the most expensive mistake in this tier's history — see [Batching](#batching-the-forward-pass-rejected).

## What it costs

Three repositories, three shapes. `cpu ÷ 24` is the ideal makespan at the default `LoadLevel::High` on this machine.

These numbers are why the tier is off by default ([adr-006](../../adr/adr-006-scout-semantic-stack.md), fourth amendment): the build lands on first contact with a workspace, before anyone asks for a semantic search. `--semantic` or `semantic.enabled = true` opts in.

| repository | files | embeddable | wall | CPU-s | cores | ratio to ideal |
| --- | --- | --- | --- | --- | --- | --- |
| this monorepo | 929 | 7,945 KB | 302 s | 5,122 | 16.5 | 1.45× |
| `repo-a` (Go, Svelte, TS, SQL) | 299 | 3,202 KB | 159 s | 2,572 | 15.7 | 1.53× |
| `repo-b` (C#) | 342 | 505 KB | 23 s | 278 | 10.3 | 2.0× |

Retrieval is not the problem and never has been: 25–34 ms on every repository above, against adr-006's "a few-ms SIMD scan" budget for 5k–50k chunks.

**Method, not just numbers.** Measure the baseline with the same harness, on the same machine, in the same session — a number carried over from an earlier measurement made a different way is a memory, not a baseline. Report CPU-seconds beside wall clock: a change that lowers wall clock by raising core count has not made anything cheaper. And never edit the working tree while a build runs; two measurements were voided that way, caught only because the store size moved when it should have been byte-identical.

## The indivisible-file model

A batch cannot finish before its largest file does, because `plan_for` embeds one file's chunks **serially inside one worker**. So the makespan is floored by the largest job, and the useful statistic is the largest file against `Σp ÷ workers` — the share one worker carries.

| batch | largest ÷ share | outcome |
| --- | --- | --- |
| this monorepo, batch 2 | 0.65× | the barrier disappears |
| this monorepo, batch 1 | 1.21× | a residual 2–3 sample dip |
| `repo-a` | 1.87× | 115 s at 22.2 cores, then 38 s at ~6 |
| this monorepo, batch 3 | 2.50× | unchanged by any ordering |
| `repo-b` | 2.90× | **predicted** a 40–45 s floor; measured 41 s |

Every batch whose largest file exceeds the share kept a tail; the one below it lost its collapse entirely. The model was committed to in advance for `repo-b` and held, which is the only version of this claim worth anything. It is right about *which* files bind and roughly how hard, and imprecise about the constant, because bytes proxy chunks and chunks proxy tokens.

**The scheduling bound that justifies it.** `max(Σp ÷ m, p_max)` is the lower bound every schedule obeys — not LPT's guarantee, which is Graham's `(4/3 − 1/(3m)) · OPT`. The lower bound is the useful half here, in the negative direction: when one job exceeds `Σp ÷ m`, no ordering finishes the batch before that job does.

## Kept, with the measurement

- **Largest-file-first draw order.** Mean 333 s → 310 s, ~7%, and every run of the new arm beat every run of the old. Total CPU unchanged, so it reorders work rather than removing it. Two runs per arm: one each was not enough, and the first pair read as a 10% gain costing 3.5% more CPU. Neither figure survived.
- **Never read a file that will be rejected.** `read_scannable` takes the size from the open handle and sniffs 8 KiB for binary before reading the rest; `Chunker::admits` refuses a path by name before it is opened at all. Previously every lockfile, vendored tree and binary was read whole and SHA-256'd on every reconcile *and every process start*. `repo-b` carries 29.1 MB of such files against 505 KB of real text.
- **Cut markdown at its headings.** `tree-sitter-md` costs 354 KB on a 26 MB binary. Boundaries are demonstrably right, and markdown also gained structural search and a symbol outline. It did **not** fix prose ranking — see below.
- **Cap one file's share of a ranked result.** Two chunks per path. A question answered in `AGENTS.md` had spent two of six places on overlapping windows of it; a schema question spent four of five on one `.sql` file. The cap re-ranks rather than truncates, and diversifies the whole ranked list so every page is a prefix of one order.
- **Withdraw low-signal files.** See [the list grows by meeting ecosystems](#the-withdrawal-list-grows-by-meeting-ecosystems).

## Apple Metal: it does not finish sooner, it costs 30× less CPU

Measured 2026-08-01 on an M1 Pro (8 cores, 6 workers at the default `LoadLevel::High`), release profile, against a **pinned clone** of `repo-a` — 308 files, 294 embedded, 3,670 chunks, corpus digest `2614b9aa9e87` verified unchanged across every arm. Two runs per arm.

| arm | wall | CPU-s | effective cores |
| --- | --- | --- | --- |
| cpu | **131.8 s** (130.2–133.3) | 887 | 6.7 |
| metal | **190.7 s** (189.9–191.5) | **29** | **0.1** |

Metal takes 45% longer and spends **30× less CPU**.

**The two stores are equivalent, not identical — and the difference between those words cost a false claim.** Both arms produce 294 files, 3,670 chunks and a store of exactly 3,450,953 bytes, and an earlier version of this section read that equal length as proof the devices agreed byte for byte. It is not. The store holds fixed-width int8 records, so equal length only proves an equal *count*. Hashing the contents shows they differ: `68ace659e83a` on the CPU against `c7ae1391c6ec` on Metal, over an identical corpus digest.

What does hold is measured directly, per vector: `cos(cpu, metal) > 0.9999` for documents and for the instruction-prefixed query path. Some int8 components land one level apart between devices, which is far below the quantization noise this document already measures — removing quantization entirely moves a margin by 0.0025 and flips 0.5% of ranks. So the conclusion stands on equivalence rather than identity: **the device stays out of the store version, and a store built on either device is valid on the other.**

The lesson generalizes past this tier. A size check cannot see a value change that preserves the count, which is precisely the failure a device comparison must detect, so `build_experiment.rs` hashes store contents and prints the digest. Two arms agreeing on a length is evidence they embedded the same number of things.

**The tier ships opt-in, `semantic.device = "metal"`, and `auto` stays the CPU.** `auto` means "the device that finishes first", and that is the CPU. Metal is for a different want: scout is a resident server sharing a machine, which is why `LoadLevel` leaves headroom by default, and 0.1 cores against 6.7 is that knob's own goal reached by another route.

Three facts a future reader needs:

- **`candle-nn` needs the `metal` feature too, not just `candle-core`.** With it on `candle-core` alone, the build links and loads and then dies on the first BERT layer norm — `no metal implementation for layer-norm`. The kernel exists (`candle_metal_kernels::call_layer_norm`); only the feature was missing. Unchanged in candle 0.11.
- **A candle GPU device aborts the process under concurrent use.** `gather` embeds files in parallel against one shared embedder; on Metal each worker opens a command encoder on the same command buffer and Metal fails an internal assertion — `A command encoder is already encoding to this command buffer` — killing the server mid-build. `CandleEmbedder`'s `gpu_lock` serializes the forward pass. It is a correctness requirement, and it means a GPU build embeds with one stream.
- **Cargo unifies features across `--target` values in one invocation.** `cargo build --target aarch64-apple-darwin --target x86_64-apple-darwin --features metal` links Metal into **both** binaries. `cargo tree --target <T>` resolves one target at a time and does not show this; only `otool -L` on the built binary does. The darwin release job therefore builds each target separately.

Known cost, unfixed: a semantic query embeds through the same `gpu_lock`, so on a Metal build it waits behind a running cold build. The CPU path cannot do that — `WorkerPool::lease` never blocks and never grants zero, precisely so a query cannot queue behind minutes of embedding.

## Batching the forward pass: rejected on the GPU as well

The GPU was the one regime where batching might have paid: padding is cheap where per-dispatch cost dominates. It was implemented, length-bucketed, and measured. It lost, and by more than the CPU did.

| arm | wall |
| --- | --- |
| metal, unbatched | **190.7 s** |
| metal, batched in caller order | 512.6 s |
| metal, batched length-sorted | 377.7 s |

`what_padding_costs_at_each_batch_granularity` in `build_experiment.rs` then measured the work each grouping implies, without a forward pass, in under a second:

| granularity | FFN (linear) | attention (seq²) | dispatches |
| --- | --- | --- | --- |
| unbatched | 1.00× | 1.00× | 3,670 |
| per-file, caller order | 1.74× | 2.17× | 492 |
| per-file, length-sorted | 1.35× | 1.51× | 411 |
| global pool, length-sorted | 1.03× | 1.02× | 127 |

Fitting `time = C·work + D·dispatches` to any two measured arms gives **D ≈ −0.03**, a negative cost per dispatch. The model is therefore wrong: batching costs materially more than the padding it adds. Padding predicts the length-sorted arm at ≈258 s; it measured 377.7 s.

*(The caller-order row was first published as 1.66× / 2.01× / 460. The grouping code found each batch's boundary by scanning and then discarded it, re-deriving the row count from the width the scan had settled on — which re-admitted the long row that stopped the scan and charged it the short width. Only the unsorted arm was affected; the sorted rows, which carry the conclusion, are unchanged.)*

**That also answers the cross-file restructure without building it.** A global pool removes nearly all padding (1.03×), so were padding the mechanism its wall clock would land at the unbatched time. That is its ceiling, and 190 s does not clear the CPU's 131.8 s. A day of restructuring was decided by one second of arithmetic — which is the argument for keeping a cheap analytic harness beside the expensive empirical one.

Two things worth keeping from the attempt:

- **The unmasked-padding defect has a second cause.** The known one is passing no attention mask (cosine 0.448). The new one: `tokenizer.encode_batch` pads to the longest row when a padding strategy is configured, so a mask built from `get_ids().len()` marks the tokenizer's own pads as real tokens — cosine 0.807. Any batched path must own padding and the mask together.
- **Bounding a batch on `rows × heads × seq²` optimizes the smaller term.** At these lengths the feed-forward block (positions × 384 × 1536) dominates attention (heads × seq²) by orders of magnitude. Bound on padded positions instead.

## Batching the forward pass: rejected

Implemented in full, measured against `main` on the same machine and repository, both cold: **429 s against 342 s, 25% slower**, at 5,466 against 5,064 CPU-seconds. Retrieval was byte-identical, so it is a pure cost result.

The premise was wrong. Batch size 1 is ruinous for an autoregressive *decoder*, where each step feeds one position. An *encoder* embedding a chunk has the sequence *as* its batch: a 200-token chunk already issues `[200, 384] × [384, 1536]` GEMMs. Batching raises `M` from 200 to `rows × 200`, which buys little, while padding every row to the bucket's longest is pure waste.

Two findings worth keeping even though the code was not: a padded batch needs an explicit attention mask (cosine > 0.9999 with it, **0.448** without), and a batch must be bounded on `rows × heads × seq²`, not tokens — a token budget is quadratic-blind, and 32 rows × 12 heads × 512² × 4 B is 402 MB for one tensor.

## Score compression: measured, and there is none

The anecdote was that `adr-006:67-83` scores **0.592** for a near-verbatim quote of its own sentence, behind an unrelated section at 0.612. Four hand-picked queries suggested systemic compression — and every one had been picked *because* it failed.

`compression_experiment.rs` replaced them with hundreds of self-labelling trials: chunk a corpus, use each chunk's own first prose sentence as the query, ask whether that chunk comes back first. Two corpora, so pool size is a variable rather than an assumption. Both come from scout's own `workspace_files`, so the corpus is the file set the lexical tier indexes and each run prints a manifest digest of it: `docs/` (390 chunks, `a9c5dfc89763`) and the repository's markdown (963, `15ab427789a8`). This file is itself in that corpus, so an edit to it moves the manifest: a self-retrieval measurement over its own repository cannot describe the tree that contains it, and the digest is how a run names the tree it did describe.

| arm | top-1 @390 | top-1 @963 | mean margin | p10 margin | spread (1–5) |
| --- | --- | --- | --- | --- | --- |
| f32 CLS | **176/206 (85.4%)** | **313/388 (80.7%)** | +0.0653 | −0.0136 | 0.1126 |
| int8 CLS (what ships) | **176/206 (85.4%)** | **311/388 (80.2%)** | +0.0651 | −0.0115 | 0.1125 |
| f32 mean-pooled | 171/206 (83.0%) | 300/388 (77.3%) | +0.0576 | −0.0199 | 0.1033 |

- **`FlatIndex`'s int8 quantization is close to free.** The estimate that motivated the experiment — 384-dimensional unit vectors have components near 0.051, so `round(x × 127)` leaves ~13 levels each and ~0.004 of cosine noise — had the magnitude right. Paired on the same vectors it moves the margin by 0.0025 on average and flips 2 of 388 ranks (0.5%), both against int8.
- **CLS pooling is the right readout.** Paired, mean loses 17 trials CLS wins and wins 6 CLS loses.
- **The absolute rate is pool-bound.** Top-1 falls from 96.6% against 25 distractors to 80.7% against 963, monotonically; a real store holds ~13,000, so the true figure is lower still. What two corpora establish is the shape, not a headline.

**The failure that prompted all of this fails in every arm — which is the actual result.** A chunk's *first* sentence is not the sentence anyone quotes, so the aggregate never contained the adr-006 case at all; the experiment now carries that query as a named probe. Against 963 chunks it scores 0.5933 at **rank 27** un-quantized, 0.5917 at rank 30 as stored, and 0.5949 at rank 221 mean-pooled — beaten in all three, un-quantized by `### Select what the tier embeds` at 0.654. Removing quantization moves it three places. That excludes quantization and pooling *for the case they were suspected of*, which no aggregate could do.

Pooling, quantization and chunk boundaries are all excluded, so the remaining lever on retrieval quality is the model.

**That conclusion was too narrow, and the section below measures the lever it missed.** The tier is dense-only: `target=semantic` calls `SemanticEngine::search` and nothing else. A near-verbatim quotation is the easiest case in retrieval and the dense leg ranks it 33rd — while `match: "literal"` on a fragment of the same sentence finds it at once. The answer was always in an index scout keeps resident, and the ranked path never consulted it.

## Hybrid retrieval: measured, and it beats dense on four probes of five

Measured 2026-08-03 with `compression_experiment.rs`, which gained two arms: `bm25` (a lexical leg over the same chunks the dense leg embeds) and `rrf` (reciprocal-rank fusion of that leg with the **stored int8** vectors, `k = 60`). Three corpora, pinned `--depth 1` clones so nothing could move underneath.

| corpus | pool | trials | int8-cls (ships) | rrf | bm25 | rrf vs dense, paired |
| --- | --- | --- | --- | --- | --- | --- |
| `glider` `aadce4386cc1` | 987 | 402 | 79.9% | **85.1%** | 87.8% | 24 win / 3 lose |
| `langfuse` `a98a7b425814` | 1,153 | 549 | 81.2% | **84.9%** | 89.8% | 37 / 17 |
| `repo-c` | 657 | 240 | 86.7% | **88.3%** | 95.0% | 7 / 3 |

**Read the aggregate with its bias in hand.** A trial's query is the target chunk's own first sentence, so term overlap with the answer is guaranteed — exactly the condition a lexical arm wins under. That is why `bm25` tops every corpus, and it is not evidence that lexical beats dense in general. The probes are the unbiased half: questions written from what a document *means*, against answers identified independently.

| probe | corpus | dense | bm25 | rrf |
| --- | --- | --- | --- | --- |
| adr-006 re-embed cost, **quoted** | `glider` | 33 | 2 | **5** |
| adr-006 re-embed cost, **asked** | `glider` | 168 | 7 | **23** |
| why batching lost | `glider` | 7 | 15 | **7** |
| grouping writes atomically | `langfuse` | 386 | 158 | **234** |
| a rule stated in another document | `repo-c` | 6 | 1 | **2** |

These are **pre-diversification** ranks. The harness reports the fused order
directly, while `SemanticEngine::search` then applies the two-chunks-per-path
cap, which can promote another file past the target. So they describe the
fusion, not the page a caller sees; the shipped page is checked separately,
end to end, below.

**Fusion beats the shipped dense arm on four probes of five, ties the fifth, and wins every corpus's top-1.**

*(Re-measured twice, after review found the harness fusing differently from the shipped code in two ways. First it ranked every document in the lexical leg, so one BM25 never reached still drew a contribution decided by tie order; correcting that changed only the `langfuse` probe, 326 → 295. Then it rebuilt lexical ranks from a score vector, breaking equal BM25 scores by document index where `SparseIndex::search` breaks them by record id — equal scores are common, same term frequency and length. Correcting that, together with splitting acronym boundaries in the tokenizer (`HTTPRequest` → `http`, `request`), moved `glider` from 86.8% to 85.3% and its batching probe from 5 to 6, and moved `langfuse` the other way, 84.3% to 84.5%. A tie order becoming defined rather than arbitrary helps some queries and hurts others; it is not a systematic bias in either direction.

Then a **third** time, after review found `SparseIndex::search` scanning a repeated query term once per occurrence — which both re-walked its posting list and added its contribution again, since Okapi weights a term by its frequency in the *document*. Deduplicating moved `glider` 85.3% → 85.1% and `langfuse` 84.5% → 84.9% and `repo-c` 87.9% → 88.3%, the `langfuse` probe 295 → 234, the asked adr-006 probe 21 → 23, and the batching probe 6 → 7, which is where fusion stopped beating dense on all five. Trial queries are one sentence each, so few repeat a term and the aggregate barely moves; the probes are full questions and move more. The figures below are the corrected ones.)*

Three findings the probes produced that the aggregate could not:

- **The first two probes are a controlled pair — the same target chunk, quoted then asked.** Dense goes 33 → 168 when the question stops quoting; BM25 goes 2 → 7. The dense leg's weakness on paraphrase is worse than the near-verbatim case that got the attention, and the lexical leg survives paraphrase because real questions still share vocabulary with their answers.
- **Neither leg dominates.** On the batching probe dense (7) beats BM25 (15), and fusion lands on dense's rank rather than improving it (7). That is the argument against shipping BM25 alone. It is also the one probe fusion does not win, and the honest shape of RRF: a leg that is wrong drags a leg that is right toward it.
- **Fusion cannot manufacture understanding neither leg has.** The `langfuse` probe asked for "writes that all succeed or all roll back" where the answer says "atomic"; the shared vocabulary is nil, BM25 has nothing to match, the model does not bridge the synonym, and every arm fails. Pure synonymy is a model problem, not a fusion problem.

**Shipped, and verified end to end at realistic scale.** A build over this repository — 926 files, **10,302 chunks**, close to the ~13,000 a real store holds — answers with `route.tier: "hybrid"` and puts the named adr-006 failure on the first page. Two gates the aggregate could not cover:

- **Code retrieval did not regress.** N1's watcher query returns `WatchBatcher.ts`, `FileWatcherTests.cs`, `watcher.rs`, the architecture spec's watcher section and `IFileSystemEventSource.cs` — all five on topic. N1 recorded the dense tier ranking the *test* first; fusion ranks the implementation that does the batching first and the test second, which for "where does the watcher decide to debounce and batch" is the better answer.
- **Paging survived the fusion.** Page two begins exactly where page one ended. This was the invariant most at risk, because the `CHUNKS_PER_PATH` cap must see one total order — so the fusion runs over the whole ranked list, never a `k`-sized window.

The lexical index costs disk the vectors do not: 16.4 MB against `store.bin`'s 9.7 MB on that repository, because every term is stored as a string in every record holding it. A term dictionary would fix it and is not built, on the same principle as everything else here — nothing has reported it as a problem.

Two things noticed in passing and worth their own work: `## Table of Contents` won the dense ranking on that failed `langfuse` probe, which is the low-signal admission class again (see [the withdrawal list](#the-withdrawal-list-grows-by-meeting-ecosystems)); and RRF is visibly dragged by the dense leg where lexical is far stronger, so a **weighted** fusion is a real lever — one that must be pre-registered and measured on its own, not tuned until these numbers improve.

Two limits, and they are why this is a shape and not a number. 963 chunks is still far from ~13,000, so nothing here bounds behaviour above 963 — what the pool sweep shows is that the flip rate between arms stays under 1% across a 38× range while absolute top-1 falls steeply. And self-retrieval over one repository's prose is a corpus about one subject, which makes distractors unusually close.

## The withdrawal list grows by meeting ecosystems

`is_low_signal` is not a design. It is a record of the repositories scout has been run against, and it has been incomplete every time it met a new one:

| found in | class | symptom |
| --- | --- | --- |
| this monorepo | lockfiles, vendored trees, minified bundles, generated sources | `pnpm-lock.yaml` twice in the top six for a question answered in an ADR; scores 0.590–0.601 across unrelated documents |
| `repo-a` | translation catalogues | `fr.json`, `ru.json`, `uk.json` took the **top three places** for a question about file watchers |
| `repo-b` | the .NET SDK's `.deps.json` | took the **top two places** for the same question, *and* was the single file dominating the build at 2.9× the share |

**The test for admitting a class: one rule fixes both the ranking and the build cost.** That is what separates a real low-signal class from a preference. Withdrawing `.deps.json` moved `repo-b` from 41 s / 338 CPU-s / 7.7 cores to 23 s / 278 CPU-s / 10.3 cores *and* cleared the results to real source.

Expect the next ecosystem to have a generated dependency manifest, expect it to be large, and expect it to sit at a mediocre distance from every query. A repository does not have to wait for us to meet it: `semantic.exclude` and `semantic.include` in `.glider/scout/config.toml`, with `SCOUT_SEMANTIC_EXCLUDE` for a trial. `server_status.tiers.semantic` reports the withdrawal counts and the costliest files so the problem is visible before the knob is turned.

## What to explore next

Every option must clear [adr-006](../../adr/adr-006-scout-semantic-stack.md): static-musl cross-compilation on five targets, pure Rust, zero C, `gemm` as the matmul backend with BLAS/MKL/Accelerate off. ONNX Runtime was rejected on exactly that.

**A better model — the only remaining lever on quality.** The compression experiment excluded everything else. Candidates candle can load from safetensors: `arctic-embed-s`/`-m`, `bge-small-en-v1.5`, `gte-small`, a code-trained model such as `jina-embeddings-v2-small-code`, and a Matryoshka model such as `nomic-embed-text-v1.5`, whose truncatable dimensions would also shrink the store. Measure, do not assume: `compression_experiment.rs` already reports top-1, margin and spread, and is the evaluation harness for any swap. A larger model also costs build time — the two must be reported together.

**Cheaper arithmetic, after a profile.** A chunk costs ~0.4 CPU-seconds, well under what the arithmetic should reach on one core. The unprofiled suspects are candle's non-GEMM operations: `candle_nn::ops::softmax` runs three tensor passes over a `[1, 12, seq, seq]` score tensor where `softmax_last_dim` is one fused pass, and GELU is a scalar loop over a `[seq, 1536]` intermediate — six of each per chunk. A vendored BERT forward could use both fused paths and prove equivalence by cosine. **Profile before writing any of it**; that is the batching lesson.

**Dividing one file across workers.** The only thing that can move the indivisible-file tail. Bounded by the same nested-parallelism hazard batching hit, so it needs the whole-build measurement, not a micro-benchmark.

**CUDA.** candle supports it behind a feature. It is per-target, forks the five-target release matrix, and sits against adr-006's "BLAS/MKL/Accelerate stay off". Apple Metal was the same shape and was measured — see [above](#apple-metal-it-does-not-finish-sooner-it-costs-30-less-cpu). The expectation it overturned applies here too: the question is not only whether a GPU finishes sooner, but what the build costs the machine while it runs.

**Already closed, do not re-open without new evidence.** ONNX Runtime (glibc-only prebuilts, adr-006). Batching the forward pass — measured twice, 25% slower on the CPU and 2.0× slower on Metal, and the analytic harness shows a cross-file pool cannot clear the CPU either. model2vec static embeddings (B4.0 spike: 0.49 semantic signal against candle's 0.85). int8 quantization as a suspect in ranking quality (0.5% of ranks flip, and removing it moves the motivating failure three places out of 963). Metal as the *default* device (45% slower to finish; it ships opt-in for its CPU cost instead).

## What not to do

- Do not compare against a number from another harness or another session. Comparing a batched build against a remembered "5 min 17 s" would have made a 25% regression look like a 20% win.
- Do not run one measurement per arm. The baseline on this machine ranges 318–349 s and 5,064–5,374 CPU-seconds on identical code.
- Do not touch the working tree while a build runs. Two runs were voided this way; the store size caught it.
- Do not conclude from hand-picked queries. Four of them said the scores were compressed; 200 said they were not.
