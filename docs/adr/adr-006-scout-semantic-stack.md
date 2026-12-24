# ADR-006: Scout Semantic Stack (embeddings, vector index, model delivery)

> Historical document from the time of development. Scout is frozen. Some documents and products that this text names are not part of this repository.

## Status

Accepted — four decisions amended (see below).

### Amendment: an opt-in Apple Metal backend, macOS-only

This ADR decided the matmul backend is `gemm` and that "BLAS/MKL/Accelerate stay off". That decision stands for every default and every release target. Scout now also compiles candle's **Apple Metal** backend on macOS behind a cargo feature, selected only by `semantic.device = "metal"`.

Why this is not the category the ADR excluded:

- **The ban protects the cross-compile.** BLAS/MKL/Accelerate were excluded because they add C to a static-musl build across five targets. `metal-rs` is objc FFI to a system framework that only a **macOS-native** build links, and the four non-darwin targets are untouched. `candle-metal-kernels` ships its `.metal` sources as strings and compiles them at runtime, so the build needs no `xcrun` and no Xcode beyond the command-line tools.
- **The five-target matrix does not fork.** The feature is off by default and passed only to the `aarch64-apple-darwin` release build. Note the trap: Cargo unifies features across `--target` values in a single invocation, so the darwin job must build each target in its own `cargo build`, and `otool -L` is the only check that catches a regression here (`cargo tree` does not).
- **`gemm` remains the default backend everywhere**, including on macOS, because `semantic.device` defaults to `auto` and `auto` resolves to the CPU.

Why it ships at all, given it is **slower**: measured on an M1 Pro, a cold build took 131.8 s on the CPU and 190.7 s on Metal — but 887 CPU-seconds against **29**, an effective 6.7 cores against 0.1. Scout is a resident background server, and this ADR's own stack notes it shares a machine with the user's real work. Metal buys the thing `LoadLevel` exists to buy. Full numbers, and the batching arms that were measured and rejected, are in [semantic-performance.md](../specs/design/semantic-performance.md).

### Amendment: the tier answers from two indexes, not one

This ADR decided one index: "brute-force flat cosine for v1, behind a `VectorIndex` trait". The tier now also keeps a **BM25 sparse index over the same chunk ids**, and fuses the two rankings by reciprocal rank (`1/(60 + rank)`, k = 60).

The reason is a failure this ADR's stack could not fix by tuning. A sentence quoted near-verbatim from this file did not retrieve this file. [semantic-performance.md](../specs/design/semantic-performance.md) had already measured and excluded quantization, pooling and chunk boundaries, and concluded the model was the only lever left. It was not. The answer was in the index the whole time, and the ranked path never read words. Measured over three unrelated corpora, fusion wins top-1 on all three (glider 79.9 % → 85.1 %, langfuse 81.2 % → 84.9 %, repo-c 86.7 % → 88.3 %) and moves that quotation from rank 33 to rank 5.

What this does **not** change:

- **The vector index stays as decided.** Flat cosine, int8, same trait, same file, same version string. The sparse index is a second file (`sparse.bin`) with its own version — chunker scheme plus tokenizer — so adopting it costs a re-chunk and never a re-embed. That is the cheap half: a cold build spends ~0.4 CPU-seconds per chunk on the forward pass, while a re-chunk only reads and splits.
- **The tool surface stays one door.** `target: semantic` is still the request. `route.tier` reports `hybrid` when both legs contributed and `semantic` when only the embeddings did, which the architecture's requested-target/resolved-route split already allows.
- **Invariant 7 still holds.** A failing leg degrades and never errors.

What it does change is the meaning of `score`. It is no longer a cosine. It is the reciprocal-rank sum, so it depends only on positions, is bounded at `0.0333`, and is not comparable between queries as a similarity is. RRF was chosen for exactly the reason that makes the score less legible: cosine and BM25 are not on one scale, so no normalization of them is honest.

Cost: the sparse index is larger on disk than the vectors it sits beside — 16.4 MB against 9.7 MB on a 926-file workspace. Postings hold terms; the vectors hold 384 int8 bytes per chunk and nothing else.

### Amendment: the tier ships on by default

This ADR chose an **opt-in** tier: the model download happened only after a user set `semantic.enabled = true`, and that setting was treated as the consent for the one network request scout makes.

That failed in practice for the ordinary reason: a capability gated behind a config file nobody creates is a capability nobody has. The tier is now **on by default**. Everything the ADR decided about *how* provisioning works is unchanged and still binding — pinned revision, checksums compiled into the binary, background fetch, never triggered by a tool call, degrade to lexical until ready, so every tool stays `openWorldHint: false`.

What changed is only *who has to act*: declining is now the explicit step, via `--no-semantic` on the command line (where MCP clients configure servers) or `enabled = false` in config. The one-time ~86 MiB download therefore happens on a first start unless declined, which the spec's network posture (`scout.md:49`) and the architecture's network note (`scout-architecture.md:75`) now state directly rather than describing it as opted into.

### Amendment: the tier returns to off by default

The previous amendment turned the tier on so the capability would exist without a config file. What shipped with it was an eager background embed of every un-provisioned workspace: 302 s wall and 5,122 CPU-seconds on a 929-file repository, extrapolating to hours on the 47k-file trees scout targets, with 18-minute query outliers and leaked servers recorded alongside it (roadmap N1). That cost lands on first contact, before anyone has asked for a semantic search, which inverts the resident-server posture this ADR relies on.

The tier is therefore **off by default** again. The previous amendment's diagnosis stands, so opting in is now symmetric with opting out rather than a config-file secret: `--semantic` on the command line, where MCP clients configure servers, or `enabled = true` in config. Passing both `--semantic` and `--no-semantic` is a startup error.

`--no-semantic` still parses and still forces the tier off — rejecting it would stop every config written against the on-by-default era from starting — but it is obsolete, absent from the usage string and the docs, and reported by `server_status` under `obsoleteSettings` so an operator can drop it. A redundant `semantic.enabled = false` is reported the same way.

Everything this ADR decided about *how* provisioning works is unchanged and still binding: pinned revision, checksums compiled into the binary, background fetch, never triggered by a tool call, degrade to lexical until ready, every tool `openWorldHint: false`. The network posture gets stronger, not weaker: a default scout downloads nothing, so `--no-telemetry` alone leaves the process making no network request at all.

> **Addendum (2026-09-01, superseded in part).** Scout's runtime `load` tool gained a `semantic` flag. A `load{semantic:true}` is now a tool call that can trigger the one-time model download. So the "never triggered by a tool call" and "every tool `openWorldHint: false`" claims above no longer hold for `load`. `load` is now `openWorldHint: true`, the second network-reaching tool alongside `send_feedback`. So `--no-telemetry` leaves the process fully offline only while semantic stays off. The provisioning *mechanism* this ADR describes is unchanged. Only its trigger surface widened.

## Context

B4 adds scout's semantic tier — natural-language search over code and prose — and the reusable `scout-retrieval` spine that the standalone `keep` knowledge server will reuse ("no second store"). Product/architecture intent is fixed elsewhere ([scout spec](../specs/scout.md) FR/NFR; [scout-architecture](../specs/design/scout-architecture.md) crate layout, tool contract, `vectors/` store, invariants). What was **not** fixed was the concrete stack: the roadmap said "local ONNX embeddings" only as a direction, and the spec listed usearch/hnsw/LanceDB as "e.g." examples. ADR-005 recorded no embedding/vector decision.

Two hard constraints from ADR-005 dominate the choice, and they are the reason "ONNX" could not be taken at face value:

- **Runtime-free, self-contained binary.** No managed runtime (no Python, no separately-installed ONNX Runtime) may be required of the user.
- **Static-musl cross-compilation on 5 targets.** scout ships `linux-x64`/`linux-arm64` (static musl, built via `cargo zigbuild`), `darwin-x64`/`darwin-arm64` (native), `win32-x64` (native). Everything must clear that bar — the same `zig cc` path that already builds ring and the tree-sitter grammars.

ONNX Runtime (`ort`/`fastembed`) fails exactly here: its prebuilt runtime is glibc-only and a static-musl build across these targets is undocumented DIY. So the runtime had to be **pure Rust**, and the choice between a real transformer (candle) and static token embeddings (model2vec-rs) — quality vs. cross-compile risk — was resolved by a **measured spike (B4.0)** rather than assumed.

## Decision

**Embedding runtime: `candle` (pure-Rust) with a BERT sentence-embedding model.** The spike proved candle cross-compiles to static musl cleanly. Load-bearing detail: `tokenizers` must be pinned `default-features = false, features = ["fancy-regex"]` — its **default** features pull the C `onig` and C++ `esaxx-rs`, whereas `fancy-regex` is pure Rust and is all BERT/WordPiece tokenization needs (verified: `cargo tree` shows no onig/esaxx/openssl, and embedding output is identical). With that config the whole embedding path is **pure Rust with zero C dependencies** — cleaner than the model2vec fallback, which pulls C `onig`. The matmul backend is `gemm` (pure-Rust SIMD); BLAS/MKL/Accelerate stay off.

**Model: `Snowflake/snowflake-arctic-embed-xs` (Apache-2.0), 384-dim**, ~90 MB f32. Chosen after a follow-up retrieval eval (below): the obvious default `all-MiniLM-L6-v2` was the *weakest* candidate, while arctic-embed-xs matches the much larger `bge-small-en-v1.5` at ~1/3 less size. Smaller fallback if the download must shrink: `bge-micro-v2` (MIT, 384-dim, ~35 MB — ≈ all-MiniLM quality at 2.6× smaller). Explicitly **excluded**: non-commercial models (e.g. jina-v4, CC-BY-NC). Note: **f16 quantization is not a shortcut** — candle 0.8's BERT forward errors on mixed f16/f32, so a smaller download means a smaller *model*, not a dtype flag; int8/GGUF BERT in candle is a later exploration.

**Model delivery: opt-in, checksum-verified lazy download into shared `~/.glidermcp/models/…`; degrade to lexical until present.** *(Implemented in B4.3. Two details this ADR left open are settled there: the **host** is HuggingFace at a **pinned revision**, and verification uses **SHA-256 constants compiled into the binary** rather than a fetched `SHA256SUMS` — strictly stronger, since the checksum never comes from the host serving the payload, and viable here only because the model+revision are fixed at build time. The trigger is the **server's own start** when `semantic.enabled = true` — still never a tool call, so the `openWorldHint: false` guarantee below is untouched.)* Never bundled in the binary. The download uses scout's already-linked `ureq`+rustls and the `SHA256SUMS`-verify pattern from `install.sh` — **not** `hf-hub`'s default `reqwest`/`native-tls` path (which pulls `openssl-sys` and breaks the musl build; see Evidence). One download serves every repo. Query-time stays fully offline; a missing/opted-out model degrades exactly as the architecture already specifies (`server_status.tiers.semantic.available:false` → `find` answers lexically). This is a **one-time, opt-in setup exception** to the spec's no-network posture — never triggered by a tool call, so `find` and every other tool stay `openWorldHint: false`. The spec's FR/NFR (`scout.md:39,49`) and the architecture's network note (`scout-architecture.md:75`) are updated in this change to record the exception, so B4.2 implementers/tests have one consistent contract.

**Vector index: brute-force flat cosine for v1, behind a `VectorIndex` trait.** A single repo (5k–50k chunks at dim 384) is a few-ms SIMD scan; no ANN structure, build cost, or dependency is justified. Persist under the architecture's reserved workspace path `.glider/scout/vectors/` (`scout-architecture.md:354`) as an int8 blob. If ANN is ever needed, use a pure-Rust crate (`hnsw_rs`/`instant-distance`, MIT) — **never** C++ `usearch`, to protect the cross-compile story.

This **revises the roadmap's "local ONNX embeddings" wording to "local pure-Rust embeddings."**

## Evidence (B4.0 spike, measured on this machine)

Two throwaway spikes built through the real toolchain (native Windows `cargo build`; static-musl `cargo zigbuild` with the CI-pinned `ziglang 0.13.0` + `cargo-zigbuild 0.20.1`). Binaries built with scout's release profile (`strip`, `lto="thin"`, `codegen-units=1`); size delta measured against an empty binary in the same crate.

| | model2vec-rs 0.1.4 | **candle 0.8.4 + all-MiniLM-L6-v2** |
| --- | --- | --- |
| native Windows build | ✓ | ✓ |
| static-musl x64 (`cargo zigbuild`) | ✓ 5.96 MB, verified static ELF | ✓ **5.08 MB, verified static ELF** |
| C dependencies | `onig` (C, via zig cc) | **none — pure Rust** (`fancy-regex`) |
| native binary-size delta | +6.0 MB | **+5.23 MB** (no downloader) |
| embedding dims | 256 | 384 |
| cos(code snippet, related NL query) | 0.49 | **0.85** |
| loads model from a local path | ✓ | ✓ (verified: cos 0.85 from a local dir, no network) |

Candle wins on every axis that matters: it cross-compiles to static musl, is pure-Rust/zero-C, is *smaller* once the downloader is dropped, and gives a far stronger semantic signal (0.85 vs 0.49). The spike thus **inverted the presumed risk** — the higher-quality option is also the lower-dependency one. The only pitfall found was `hf-hub`'s default `reqwest`→`native-tls`→`openssl-sys` chain failing the musl link; the fix (and scout's real design) is to load the model from a path scout provisions itself, never via `hf-hub`.

### Model comparison (which BERT model)

A small code-retrieval eval — 12 realistic snippets, 10 natural-language queries, top-1 accuracy + MRR, all candle-loaded at f32 (bge-style models given their query-instruction prefix). Directional, not a benchmark, but the gaps are wide:

| model | size (f32) | dims | top-1 | MRR |
| --- | --- | --- | --- | --- |
| `all-MiniLM-L6-v2` | 90.9 MB | 384 | 6/10 | 0.657 |
| `bge-micro-v2` | 34.8 MB | 384 | 6/10 | 0.706 |
| **`snowflake-arctic-embed-xs`** | 90.3 MB | 384 | **9/10** | **0.920** |
| `bge-small-en-v1.5` | 133.5 MB | 384 | 9/10 | 0.925 |

The obvious default (all-MiniLM) is **dominated**: `bge-micro-v2` is 2.6× smaller *and* slightly better, and `arctic-embed-xs` is the same size but far better (9/10 vs 6/10) — nearly matching `bge-small` at 40 MB less. Hence **arctic-embed-xs** as the default. Also confirmed here: loading any of these with candle's `DType::F16` fails (`dtype mismatch in add, lhs: F16, rhs: F32`) — f16 is not a drop-in download-halving trick in candle 0.8.

## Consequences

Positive:

- semantic search and the B5 memory spine run in the same self-contained binary, no runtime install, fully offline at query time
- pure-Rust embedding path adds no new C/C++ cross-compile surface — rides the existing `zig cc` pipeline that already builds ring and the grammars
- binary grows only ~5 MB for the runtime (the ~90 MB model is downloaded, not bundled), staying within scout's size discipline
- the flat-index-behind-a-trait keeps v1 dependency-free while leaving an ANN upgrade path

Chunking (B4.4): a match is only as good as the unit embedded. Where a shipped tree-sitter grammar covers a file, chunks now follow **declaration boundaries** — a whole function/type with its doc comment and attributes — instead of blind line windows, so a hit returns a coherent unit rather than an arbitrary 40-line slice; files with no grammar keep line windows. The chunker is composed at the **server** layer (it needs both `scout-structural` and the retrieval spine, which no single tier crate may bridge) and plugs into the engine through the same `Chunker` trait the fallback uses. The persisted store's version pins the chunker scheme alongside the model+dim, because a boundary change is invisible to the per-file content hash — so **upgrading re-embeds each provisioned repo once** (a background reconcile, the tier degrades to lexical meanwhile).

Tradeoffs / follow-ups for B4.1–B4.2:

- semantic requires a one-time, first-use, opt-in model download; until then the tier is unavailable and `find` degrades to lexical (by design, invariant 7). **Done in B4.3**: `semantic.enabled = true` is the whole opt-in — the server provisions the model on its next start, in the background, and `server_status.tiers.semantic.reason` names the step it is on so "not ready yet" is distinguishable from "misconfigured"
- `hf-hub` must not be used as the downloader (openssl); scout provisions the model via its own ureq/rustls path
- CI must exercise the pure-Rust embedding crates on all 5 release targets; B4.0 verified `x86_64`- and `aarch64-unknown-linux-musl` locally, macOS/Windows are native pure-Rust builds (lowest risk)
- download is ~90 MB f32 safetensors (arctic-embed-xs). f16 is *not* a quick halving (candle 0.8 BERT errors on mixed dtype); a smaller fetch means the smaller `bge-micro-v2` (~35 MB, lower quality) or a future int8/GGUF path. If a f16/int8 arctic variant is wanted, scout would host the pre-converted weights it downloads (HF ships f32)
