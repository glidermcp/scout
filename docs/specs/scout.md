# Scout Product Spec

> Historical document from the time of development. Scout is frozen. Some documents and products that this text names are not part of this repository.

Published as `@glidermcp/scout`; command `scout`.

## Purpose

`scout` is the universal, read-only code-intelligence MCP in the portfolio. The agent sends a scout ahead to survey unknown terrain — *any* repository, *any* language — and it reports back what it finds. It answers questions about code, both fuzzy and precise, and never mutates code. Its embedding/retrieval spine (`scout-retrieval`) is a deliberately shared lower layer that the standalone `keep` knowledge server also reuses — but project memory is `keep`'s, not scout's.

It is the **universal baseline**: standalone, it covers every language, including C# and TS/JS. The compiler-grade servers (`glider`, `tglider`) are the **precision upgrade** for their languages — strictly better where present (cross-project rename, impact analysis, stable keys, and edits), so `scout` defers to them. Where they are absent, `scout` still answers, so there is no coverage cliff.

> Naming note: `scout` is read-only code intelligence and stores no knowledge of its own. Two other portfolio products carry "memory" in some sense, and `scout` is neither: `glider-memory` is the planned `.NET` heap/memory-analysis MCP (a `dotMemory` analog), and `keep` is the standalone agent-knowledge / project-memory server (`remember`/`recall`) that reuses `scout`'s embedding spine but is its own product.

## Mandate: never mutates workspace source

`scout` never modifies workspace source code. Semantic edits (rename, move, organize) require compiler-grade correctness and the safety machinery — preview, version-checks, cross-project rename invariants — that only Roslyn and the TS compiler provide. Editing stays in `glider`/`tglider`.

The boundary is about *source code*, not all side effects: `scout` does write to its own state — the search/embedding index under `.glider/`, the shared per-user product state under `~/.glidermcp` (install id and telemetry spool, per the reused telemetry model), and a one-time repo-local git exclude entry so `.glider/` never dirties `git status`. None of those writes touch tracked source files. So the contract for implementers and agents is precise: **no tool edits source; writes are confined to Scout's own state — the workspace index, shared per-user product state, and the git exclude entry** (write-root details: [scout-architecture](design/scout-architecture.md)).

## Positioning: tiers and routing

`scout` provides two kinds of answer over all languages:

| Capability | Kind | Backed by |
| --- | --- | --- |
| lexical search (strict literal/regex: exhaustive, deterministic; fuzzy: ranked, frecency) | fuzzy | resident index (integrate [`fff`](https://github.com/dmtrKovalenko/fff)) |
| structural search (syntactic patterns) | fuzzy | tree-sitter / ast-grep |
| semantic search ("code about X") | fuzzy | hybrid retrieval: local embeddings + a BM25 index over the same chunks |
| definitions, references, implementations, call hierarchy, symbols, hover/type info | precise | language servers (LSP) |

**Routing rule** (stated in all servers' instructions): *if `glider` or `tglider` is installed, prefer it for its language; otherwise use `scout`.* A preference, not a hard scope boundary — `scout` covers C#/TS too, it just yields to the compiler servers when they are present. **Text search is the exception**: `tglider` has no text-search tool (adr-008), so literal and regex hunts in TS/JS are `scout`'s even when `tglider` is installed, and `glider`'s `search_text` reads only its loaded documents. As an optimization, `scout` detects sibling compiler servers and **skips standing up that language's LSP backend** when `glider`/`tglider` already cover it, saving resources.

## Functional Requirements

- index a workspace of arbitrary languages and file types from a single root, honoring `.gitignore` and standard ignore conventions
- expose **one primary `find` tool** that routes internally across lexical, structural, and semantic backends by query shape, returning ranked (or, for strict modes, exhaustively enumerated), paged, workspace-relative results with line/column spans
- support lexical search in two contracts: **fuzzy** — ranked (not yes/no) results with frecency-aware ordering — and **strict** literal/regex — exhaustive within scope, deterministically ordered so audits and refactor prep can rely on completeness rather than relevance
- support structural search: tree-sitter / ast-grep-style syntactic patterns over supported grammars
- support semantic search over code and prose by **hybrid retrieval**: local embeddings fused with a BM25 index over the same chunks, by reciprocal rank. Two rankings, not one, because embeddings alone miss text that quotes the answer almost word for word. `route.tier` reports `hybrid` when both legs shaped the page and `semantic` when only the embeddings did. The `score` therefore orders one result set and is not a similarity. Embedding and retrieval run locally with **no network calls at query time**; the embedding model itself is provisioned once — the tier is **off by default**, so `--semantic` (or `semantic.enabled = true`) is the consent for that one request, after which the server fetches and checksum-verifies the model on its next start, in the background and never as part of answering a query — and semantic degrades to lexical until the model is present (stack + provisioning: [adr-006](../adr/adr-006-scout-semantic-stack.md))
- support **precise read navigation across all languages** via language servers: definitions, references, implementations, call hierarchy, document/workspace symbols, hover/type info — read-only, deferring to a sibling compiler server when one owns the language
- keep the index fresh incrementally from a file watcher, not full re-scan per change
- return structured, LLM-oriented results that name a follow-up (e.g. hand a hit to a compiler server for safe editing)
- detect sibling compiler servers and route by the portfolio rule — prefer `glider`/`tglider` for their language when installed, else `scout` — naming the sibling's tool in result hints. `scout` never calls those servers, and neither calls `scout`. The reverse direction — `glider`/`tglider` answering their own `search_text` from a resident `scout` child — is gone: `glider` answers from its loaded documents per adr-007, and `tglider` dropped `search_text` altogether per adr-008

## Non-Functional Requirements

- **distribution must not impose a managed runtime on the user**: ship as a self-contained native binary, wrapped per ecosystem (`npx @glidermcp/scout`, Homebrew, `curl | sh`), so a TS-only shop never installs `.NET` and a `.NET`-only shop never installs Node — the binary is the product, the wrapper is packaging
- **local-first / no network**: indexing, embeddings, retrieval, and language-server orchestration run entirely on the workspace with no query-time network calls, matching the suite's workspace-scoped, no-spyware posture. The one exception is **one-time setup provisioning** — downloading the semantic embedding model. The tier is off by default, so this happens only after `--semantic` (or `semantic.enabled = true`) enables it, once per user (the model lives under `~/.glidermcp/models/`) in the background (semantic degrades to lexical until present) and never as part of answering a query; a default scout downloads nothing, so `--no-telemetry` alone leaves it making no network request at all; see [adr-006](../adr/adr-006-scout-semantic-stack.md)
- resident index in a long-running process: pay the filesystem walk and ignore-parsing cost once, answer repeated queries in low single-digit milliseconds
- bounded memory and on-disk index size, stored under `.glider/scout/` (a sibling of `.glider/glider-trace/` inside the shared `.glider/` root), with documented footprint per N files
- results compact and paged; never dump raw file contents when a span suffices
- **graceful degradation**: if a tree-sitter grammar, embedding model, or language server is unavailable, the remaining tiers still answer — lexical search is always available as the disk-ground-truth floor

## Scope Assumptions for MVP

- lexical tier first, shipped as a runtime-free native binary, to prove cross-ecosystem distribution before building heavier tiers
- one `find` tool surface from the start, even if early versions only route to lexical
- structural, semantic, and LSP-navigation tiers added as backends behind stable tool surfaces, not as a sprawl of new tools
- index location, footprint, and watcher integration follow the patterns already proven by `glider`/`tglider` watchers and `.glider/glider-trace/` storage

## Deferred Scope

- any code mutation — permanently out of scope; editing stays compiler-grade
- cross-repo / multi-workspace federated search
- team-shared or remote-hosted indexes and memory (stays local-first in v1)
- bundling language servers rather than discovering/auto-provisioning them (MVP may rely on user-present servers with degradation)
- natural-language-to-structural-pattern translation beyond simple query-shape routing

## Dependencies

- **B0 stack/distribution ADR** ([adr-005](../adr/adr-005-scout-stack.md)): Rust native core, distributed npm-first as a scoped package with Homebrew / `curl | sh` fast-follows; read-only mandate; universal baseline with compiler-grade upgrade.
- **Architecture design spec** ([scout-architecture](design/scout-architecture.md)): process model, crate layout, the `fff` integration decision, the tool surface with input/output schemas, fuzzy-vs-strict semantics, and how the LSP tier composes with the lexical index.
- a local embedding and retrieval stack for the semantic tier — **settled by [adr-006](../adr/adr-006-scout-semantic-stack.md)**: pure-Rust `candle` with `snowflake-arctic-embed-xs`, a flat int8 cosine index, and a BM25 index over the same chunks. ONNX Runtime was rejected because its prebuilt runtime is glibc-only, and C++ `usearch` because it would put at risk the static-musl cross-compile adr-005 requires
- tree-sitter grammars (and/or ast-grep) for the structural tier
- a language-server orchestration strategy (discover user-installed servers; bundle or auto-provision a curated set later) for the precise-navigation tier
- a shared watcher contract so the index stays incremental, reusing the debounce/batch patterns already in the `.NET` and TS watchers
- control-plane and telemetry contracts reused, not reinvented
