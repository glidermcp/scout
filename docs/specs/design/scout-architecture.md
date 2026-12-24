# Design Spec: Scout Architecture

> Historical document from the time of development. Scout is frozen. Some documents and products that this text names are not part of this repository.

> Response format update: MCP tools default to `responseDetail: "compact"`.
> Use `responseDetail: "full"` for the original envelope described below.
> Compact search returns `root`, `complete`, and `matches`; `next` supplies arguments for another page or scan leg.
> Automatic routes, partial coverage, degradation, and recovery remain explicit.
> Read the `scout://guide` MCP resource for the current response contract.


Genre: a **design / "how it works"** spec. Unlike the other documents in this directory it describes a subsystem that is about to be built rather than one that exists; it fixes the architecture, the tool surface, and the input/output contracts so that B1+ implementation slices have a stable target. Product requirements: [scout spec](../scout.md). Stack/scope decisions: [adr-005](../../adr/adr-005-scout-stack.md). Sequencing: scout-roadmap.

## Scope

Covers: process model, crate layout, the `fff` integration decision, the MCP tool surface with input/output schemas, fuzzy vs strict search semantics, how the LSP tier composes with the lexical index, watcher/index freshness, on-disk storage, and the npm package-naming contract. Does not cover: licensing/entitlement mechanics for Rust (tracked separately per adr-005), npm publish workflow plumbing.

## Process model

`scout` is a single long-running native process speaking MCP over stdio (the resident-index requirement in the spec rules out a per-query CLI). One process serves up to 16 explicit roots through repeated `--root <path>` arguments. Without an explicit root, startup selects the git repository or worktree enclosing the process cwd, else the cwd. The git step is what lets one MCP entry serve a main checkout and its worktrees: no literal path can name two directories.

The MCP-roots step has no bridge yet: `main` always passes an empty slice, by decision. `resolve_root` keeps a dormant parameter that would accept client roots, but nothing fetches them. A server reads a client's roots only through a `roots/list` request. SEP-2260 permits that request only while a server handles a client request, and startup is not one. The roots API is also deprecated in rmcp 3.1.4 (SEP-2577).

Among scout's CLI-agent clients — Codex, Copilot CLI, Continue, Windsurf — roots is absent, or static where present (Claude Code, Cursor). A static client never sends `notifications/roots/list_changed`, so an auto-repoint would almost never fire. `listChanged` clusters in IDE clients (VS Code, JetBrains), not scout's audience. So explicit `load` stays the repoint primitive, and the dormant slot waits for the landscape to change. Inside the process:

```text
┌──────────────────────────────── scout (one process) ───────────────────────────────┐
│  MCP stdio host ── tool registry ── response envelope (success/data/meta/error)    │
│        │                                                                            │
│      router  (one `find` front door; routes by explicit params + query shape)      │
│     /   |   \_______________________                                                │
│ lexical structural semantic        LSP orchestrator                                 │
│  (B1)    (B3)       (B4)     (B6: external servers, lazy)                            │
│     \      |        /                                                               │
│      resident index  ◄── watcher (debounce/batch/gate) ──►  .glider/scout/ store    │
└──────────────────────────────────────────────────────────────────────────────────────┘
```

Every tier is a backend behind stable tool surfaces (spec: "not a sprawl of new tools"). A missing tier degrades, never errors: the router falls through to the next tier and records the fallback in `meta.degraded`.

## Root-set coordinator

The multi-root plan specifies the complete lifecycle and aggregation contract.
The following rules extend the legacy one-root response examples in this document.

`load` accepts exactly one of `root` or `roots: [{root, semantic?}]`.
`mode: replace` selects only the named roots. `mode: add` updates named roots and preserves unnamed root snapshots.
Runtime paths must be absolute. Startup paths retain relative-path support.
Named roots re-read their configuration before publication. Invalid paths, aliases, configuration, and authorization refuse the complete request.
Membership and generation publish atomically. Prepared candidates stop their services after a failed transition.
A same-store replacement can freeze an old semantic writer before later activation fails.
Membership remains unchanged; status discloses the frozen state and directs a retry.

Each canonical directory has a stable opaque root ID, its own configuration, watcher, freshness gate, and persistent stores.
Separate worktrees retain separate IDs, including worktrees with a `.git` file.
The deepest loaded root owns a file for queries. Parent-only selectors still exclude loaded descendants.
This ownership overlay filters every search tier and semantic corpus statistic without changing persistent root membership.
Removing a child restores parent-indexed files under the parent's ignore rules.

`scope.rootIds` selects find roots. Optional `rootIds` selects sync or unload roots; omission selects all roots.
Unknown, empty, or duplicate selectors refuse the complete request.
Each request captures one immutable root set. Retirement waits for captured requests before stopping services.
A retirement registry prevents a replacement from opening a second writer on the same store.

One root retains legacy result paths and fields. Multiple roots return `root: null`, a root table, and root-qualified matches.
Strict scans share an absolute deadline, preview cap, parse cap, deterministic ordering, total count, and page window.
Coverage includes unvisited roots and grammar gaps. A complete miss requires complete coverage of every selected root.
Composite scan tokens verify all earlier owned prefixes, including prefixes in completed roots.
Owned-file identities ignore edits below excluded loaded descendants.

Fuzzy queries collect a bounded global candidate set before ranking and paging.
Mixed native/fuzzy symbol queries reserve half the global horizon for each route and save one merged snapshot.
Native declarations precede globally ranked fallback candidates; numeric scores apply only to fallback candidates.
One process cache retains at most 32 immutable snapshots and 32 MiB for two minutes.
Semantic queries compute dense scores and BM25 corpus statistics across compatible eligible roots before one RRF pass.
Diversification uses root ID and relative path. Enabled but unavailable or incompatible roots require whole-query lexical fallback.
Explicit semantic requests disclose disabled roots. Automatic semantic routing requires every selected root to be ready and compatible.

Process policy follows the active root for one root and the startup primary configuration for multiple roots.
CLI overrides remain process-wide. One resized Scout pool admits managed work across current and retiring states.
FFF search pools and Candle CPU matrix threads remain backend-owned and system-derived.
The worker option bounds Scout-managed work; `resourceLimits.backendPools` discloses the backend limitation.
Initial FFF scan setup uses serialized admission and retains admission through actual cancellation completion.

Model sharing and semantic compatibility use verified weights, tokenizer, configuration, and fixed embedding options.
Weak registry entries share compatible resolved-device handles without retaining them after the last root unloads.
Fallback device notes remain per requesting root. Store versions and vector-cache namespaces include verified artifact identity.
Older unidentified semantic stores rebuild once without removing downloaded model artifacts.

## Crate layout

Cargo workspace at the repository root:

```text
scout/
├── Cargo.toml                 # workspace
├── crates/
│   ├── scout-core/            # workspace root, config, ignore rules, watcher, operation gate
│   ├── scout-retrieval/       # B4: embeddings + vector and BM25 indexes (the shared spine)
│   ├── scout-lexical/         # B1: fff-backed path index + content search (fuzzy/literal/regex)
│   ├── scout-structural/      # B3: ast-grep patterns over linked tree-sitter grammars
│   ├── scout-semantic/        # B4: semantic-search backend over scout-retrieval
│   ├── scout-lsp/             # B6: language-server discovery, lifecycle, LSP client
│   └── scout-server/          # MCP stdio host, tool registry, schemas, router
├── npm/                       # @glidermcp/scout wrapper + per-platform binary packages
└── tests/                     # e2e: fixture polyglot repo, schema snapshots
```

`scout-core`, `scout-lexical`, and `scout-server` landed in B1, `scout-structural` in B3; the other crates are added by their slices. The dependency rule is layered, not flat: `scout-server` → tier crates → **shared lower layers** (`scout-retrieval`, `scout-core`) → nothing. Tier crates (`scout-lexical`/`structural`/`semantic`/`lsp`) never depend on *each other* — the router composes them — but they may depend downward on the shared layers. `scout-retrieval` — the embedding and index implementation, vectors and BM25 alike — is a deliberately shared lower layer: `scout-semantic` consumes it here, and the standalone `keep` knowledge server reuses the same crate rather than duplicating a store. `scout-retrieval` lands with B4 (its first consumer).

## The `fff` decision: integrate as a dependency, do not copy

The question "do we copy `fff` source and add features to it" resolves to **no — depend on it as a crate and keep our features in our own crates**. The facts (verified 2026-07-03):

- `fff` ([github.com/dmtrKovalenko/fff](https://github.com/dmtrKovalenko/fff)) is a **file-search SDK, not a TUI**: a library designed to be embedded in long-running host processes. Core type `FilePicker` (+ thread-safe `SharedFilePicker`) holds a resident index fed by a background indexer and a `notify`-based watcher.
- Published on crates.io as **`fff-search`** (0.9.x stable + daily nightlies), **library-only** (`rlib`/`staticlib`/`cdylib`, no bin target). Sibling workspace crates: `fff-grep` (content search: SIMD literal / regex / Smith-Waterman fuzzy per line, with auto-fallback), `fff-query-parser` (query constraints like `*.rs !test/ shcema`).
- Frecency is built in and persistent: an LMDB-backed `FrecencyTracker` (access + modification scores, git touch-history warm-up) plus a `QueryTracker` combo-boost. Its DB locations are configurable (`FFF_FRECENCY_DB` etc.) — scout points them into `.glider/scout/`.
- **License: MIT** throughout (including the `frizbee`-derived SIMD fuzzy core, also MIT) — legally fine to embed in a closed-source commercial binary, and equally fine to fork or vendor with notices retained if that's ever needed.
- Health: ~9.5k stars, very active (pushed daily), but **single maintainer and pre-1.0 API churn** — the two real risks.

Decision and mechanics:

- **`scout-lexical` depends on `fff-search` + `fff-grep`, pinned to an exact published patch** (e.g. `fff-search = "=0.9.6"` — a real crates.io release. Not `=0.9.x`: in Cargo's semver grammar `x` is a wildcard, so `=0.9.x` ≡ `=0.9` and matches *any* `0.9.z` — it resolves without error and silently floats to the newest patch on `cargo update`, which is exactly the churn the pin exists to prevent; the pin must name the full patch to actually pin. Upgrades are deliberate, reviewed bumps, so nightly churn never reaches us). Scout's own capability — the MCP surface, the strict/exhaustive contract, routing, `.glider/` persistence layout, watcher gating — lives in `scout-lexical`/`scout-server` *around* fff, never as edits inside a copied fff tree. Upstream fixes stay one `cargo update` away; our diff surface stays zero.
- **Bus-factor hedge, if ever needed: fork under the `glidermcp` org and pin by git tag** — a fork preserves history, license notices, and an upstreaming path; pasting files into our tree does none of that. This is a contingency, not the plan.
- **Rejected: reimplementation** from components (`ignore` + `nucleo`/`frizbee` + ripgrep's `grep-searcher`/`grep-regex`). All the pieces exist, but fff has already assembled exactly the resident-index + frecency + typo-tolerant-matcher system the spec calls for; rebuilding it buys only independence we can get more cheaply by forking later. Kept as the documented fallback if fff's API shape proves hostile.
- Note: upstream ships its own `fff-mcp` server binary. Scout is not that — scout is a multi-tier product (structural/semantic/LSP, entitlements) that *embeds* fff as its lexical backend. We use the library crates, not their MCP layer.

What fff supplies: the resident path+content index, SIMD fuzzy matching, frecency ranking, and grep modes. What is always ours: the tool surface and schemas, the strict/exhaustive completeness contract, tier routing, and the `.glider/` storage contract.

## Tool surface

Follows the conventions proven by `glider` (envelope, paging, `pathStyle`, hints), adapted to Rust. No tool mutates **workspace source** — that is the permanent mandate. `readOnlyHint` in MCP means "does not modify its environment," and we draw the line by *what the write is*, not merely whether bytes hit disk:

- **Derived-cache writes are read-only for consent.** Scout's index and frecency data under `.glider/scout/` are a materialization of the filesystem's own state. A query tool that refreshes that cache — `find`'s freshness-gate flush — produces the same answer whether the cache was warm or cold; it creates no state not already implied by the workspace. So `find`, `server_status`, and all six navigation tools are `readOnlyHint: true` even though `find` may flush pending index batches as a side effect. This exemption is scoped to the derived cache and is stated so clients can rely on it.
- **Tools whose *purpose* is a write are non-read-only.** `sync` exists specifically to mutate the index on demand (and `sync {full: true}` rebuilds it) → also `readOnlyHint: false, destructiveHint: false`. `send_feedback` publishes a report an agent wrote, and `load`/`unload` repoint or free the resident index — the same pair. Marking these non-read-only stops an approval flow from treating a deliberate durable write, or a deliberate publication, as a free read — a safety property, not cosmetics.
- **Every tool but `send_feedback` and `load` is `openWorldHint: false`.** Scout is local-first / no-network (spec NFR): all tiers — lexical, structural, semantic, LSP orchestration — operate on the workspace and local process only, never an external service. Setting `openWorldHint: false` explicitly (as glider's tools do) keeps clients that conservatively default an omitted hint from presenting local search/navigation as external-world tools, which would add needless approvals and risk connector review. Two things touch the network: telemetry (opt-out batch reporting), and — for the semantic tier — a **one-time download of the embedding model** (the semantic tier is **off by default**; `--semantic` or `semantic.enabled = true` enables it, and the next start then fetches the model in the background, verifying every file against checksums compiled into the binary, so a default process stays fully offline). The server's own start triggers that download, and **since #533 a `load{semantic:true}` can trigger it too** — which is why `load` is `openWorldHint: true`; `find` degrades to lexical while the model is absent (see [adr-006](../../adr/adr-006-scout-semantic-stack.md)). Telemetry is not an MCP tool, so every search, navigation and operational tool still stays `openWorldHint: false`.

  `send_feedback` (B1, feedback.md) is one such tool, and by purpose rather than accident: it exists to publish a report to an external service, so it is `openWorldHint: true, readOnlyHint: false, destructiveHint: false`. A client that treats it as an external-world tool is right, and an approval prompt on it is wanted. `load` is the other, because `load{semantic:true}` can start the model download (its `openWorldHint: true` says so). One property survives intact: **a tool call still never triggers telemetry.** And `--no-telemetry` leaves the process offline only while semantic stays off — that flag disables feedback, as do `DO_NOT_TRACK=1` and `GLIDER_FEEDBACK=0`, but it does not stop a `load{semantic:true}` (or a `--semantic` start) from provisioning the model.

| Tool | Slice | Purpose |
| --- | --- | --- |
| `find` | B1 | The primary front door: lexical (B1), structural (B3), semantic (B4) search behind one surface |
| `server_status` | B1 | Index/watcher/tier health, sibling compiler-server detection |
| `sync` | B1 | Flush pending watcher changes into the index now |
| `send_feedback` | B1 | Report a gap to the scout developers as a public GitHub issue (feedback.md) |
| `changed_symbols` | FR1 | Resolve a diff to the declarations it changed, for review (review-primitives.md) |
| `goto_definition` | B6 | LSP: definition for a position |
| `find_references` | B6 | LSP: references for a position |
| `find_implementations` | B6 | LSP: implementations for a position |
| `get_call_hierarchy` | B6 | LSP: incoming/outgoing calls for a position |
| `get_symbols` | B6 | LSP/tree-sitter: document outline or workspace symbols |
| `get_hover` | B6 | LSP: hover/type info for a position |

Structural and semantic search are **not** new tools — they are `find` routes, per the spec. LSP navigation gets dedicated tools because its inputs are position-shaped, not query-shaped, and overloading `find` with `{path, line, column}` inputs would wreck the schema.

### Response envelope (all tools)

```jsonc
{
  "success": true,            // false => operation failed; error is set
  "data": { /* tool-specific */ },
  "meta": {
    "durationMs": 12,
    "partial": false,          // hit a limit/timeout; results incomplete
    "degraded": null,          // e.g. "semantic tier unavailable: building the semantic index; answered lexically"
    "indexRevision": 41823,    // monotonically increasing index generation
    "semantic": {              // present only when a find asked for the semantic tier
      "state": "building",     // disabled | building | ready | degraded
      "reason": "building the semantic index",
      "percentComplete": 62.5, // while building, from measured byte throughput
      "etaSeconds": 90         // seconds until ready; decide whether to wait or take the lexical answer
    }
  },
  "error": null                // string when success=false
}
```

`success: true` with zero matches is a valid empty result, not an error — same contract as glider.

Multi-root answers retain the numeric `meta.indexRevision` as the maximum revision of the selected roots.
They also return `meta.rootRevisions`, with one `{rootId, indexRevision}` entry per selected root.
This vector detects changes to a root whose revision stays below another root's revision.
Compact `find` answers return the same vector as `rootRevisions`.
Single-root answers retain their existing numeric field and omit the vector.


### `find` — input schema

```jsonc
{
  "query":  "string (required)",
  "target": "auto | files | content | symbols | structural | semantic",  // default auto
  "match":  "auto | fuzzy | literal | regex | word",                      // default auto
  "case":   "auto | sensitive | insensitive",   // default auto = smart-case
  "scope": {                     // all optional; ANDed
    "pathPrefix": "src/api",
    "globs": ["*.rs", "!*_test.rs"],
    "languages": ["rust", "typescript"]
  },
  "skip": 0, "take": 50,
  "maxPreviewChars": 200,
  "pathStyle": "relative"        // relative (default) | absolute
}
```

`pathStyle` note: the *parameter* follows glider's convention, but the *default* deliberately deviates — glider defaults to `absolute` (its `ParsePathStyle` fallback), while scout defaults to `relative` because the product FR requires "workspace-relative results". Clients porting from glider must pass `pathStyle: "absolute"` explicitly to keep their behavior.

Path rule: **output paths always use forward slashes, on every platform, in both styles** (relative `src/api/handler.rs`, absolute `C:/repo/src/api/handler.rs`). Inputs (`scope.pathPrefix`, globs) accept `/` or `\` and are normalized before matching; prefix matching is case-insensitive on Windows, case-sensitive elsewhere.

Routing:

- `target: "auto"` — an explicit strict `match` decides first. `literal`, `regex`, and `word` each name an exhaustive search over text, so the target is **content** and no shape rule runs. The `/re/` and `"quoted"` markers state the same intent and pin the route the same way. A path-shaped query loses the `files` route through that pin, so a pinned `literal` or `word` search carries a hint naming it — a pinned `regex` does not, because a backslash makes `\bword\b` look path-shaped and the advice would be wrong. `match: "fuzzy"` does not pin: it asks for a ranking, which the `symbols` and `semantic` routes also answer. Where the caller states no strict mode, query shape decides, in order: a pattern with structural metavariables (`$NAME`, `$$$`) → structural; a path-like token (contains `/` or a file extension) → files; a **single identifier-shaped token** (one word, no whitespace, matches `[A-Za-z_][A-Za-z0-9_]*`, especially CamelCase/snake_case) → **symbols** (which triggers the first LSP spawn per the LSP section, degrading to tree-sitter/lexical when no server is available); a natural-language question (multiple words, no path/regex shape) → semantic when available; otherwise content. The single-identifier→symbols rule is what makes a bare `find "handle_request"` reach the symbol route instead of falling through to content search.
- `match: "auto"` — fuzzy for `files`, literal for `content`; `symbols` use a deterministic name match, not fuzzy (the native tree-sitter outline is unranked and carries no `score` — see the degradation table; only the lexical fallback for a grammar-less scope is fuzzy/ranked). A query wrapped in `/.../` forces regex; a quoted query forces literal.
- `case: "auto"` — smart-case: case-sensitive iff the query contains an uppercase character. `sensitive` and `insensitive` force the mode unconditionally, so an uppercase acronym or PascalCase term can still be matched case-insensitively (which a boolean flag could not express).
- Every response echoes the resolved route in `data.route` so the agent learns the heuristics and can pass explicit params next time. `data.route` alone reads as a confirmation, not as a warning, so a caller who stated a `match` and got another one is told in `meta.degraded` as well: `"requested match '<asked>'; answered with '<answered>'"`, added to any tier reason already there. This compares the match that *answered*, after the `structural` and `symbols` tiers settle their runtime degradations, so no route can drop a stated mode in silence (issue #311).

### Tier degradation behavior

`find` accepts every `target` from day one (the schema is stable across slices): a target is answered by its native tier where that tier ships, and from the lexical tier otherwise. `meta.degraded` is set whenever the resolved target's native tier is unavailable — whether the target was explicit or auto-resolved — and `data.route` echoes the *resolved* target with the *answering* tier, so degradation is fully observable (invariant 9). Auto's semantic step is skipped while unavailable (the routing rule already says "semantic when available"), so natural-language queries auto-route to `content` with `degraded: null`; the identifier→symbols rule still fires and then degrades, keeping `auto` behavior stable across slices.

| Resolved target | Answer in this build | `meta.degraded` | `hints` |
| --- | --- | --- | --- |
| `symbols` | **native** since B3.1: a tree-sitter declaration outline over the scoped files whose language has a linked grammar (`server_status.tiers.structural.grammars`), `route.tier: "treesitter"`, each match carrying `symbol:{name,kind,container}` read from the parse tree, deterministic order and no `score`. In JS/TS the outline follows **bindings**, not just the `function`/`class` keywords: `const f = () => {}`, a class field `f = () => {}`, and an object property `f: () => {}` are all symbols (the last two reported as `method`, contained by their class or by the identifier the object literal is bound to), because that is how most modern JS/TS actually declares functions. C# is covered to the same depth: properties, events, delegates, indexers, operators, finalizers, local functions, and field-bound lambdas are symbols alongside types and methods (properties alone are roughly a third of the symbols in a typical C# repo), rather than types and methods only. Where only *some* scoped files have a grammar the outline answers natively for those and reports **`exhaustive: false`** with `meta.degraded` naming the uncovered languages — the same partial-coverage rule the `structural` row states, since both tiers filter their scope identically. Degrades wholesale only where *no* scoped file has a grammar — then lexical **fuzzy** identifier search (ranked, `score`, `exhaustive: false`), fabricating **no** `symbol` objects (`name`/`kind`/`container` from a syntactic outline are honest; the fuzzy tier has none to give) | `null` only on a **fully covered** native answer; on a **partially covered** one, `"symbols answered natively for <covered langs>; scoped files in <uncovered langs> have no shipped grammar and were not covered by the outline"`; on a fallback, `"symbols tier has no grammar for this scope (this build parses <grammars>); answered with lexical fuzzy identifier search"` | on partial coverage, a retry naming the uncovered languages; on fallback: `{target: "content", match: "word"}` for an exhaustive occurrence search |
| `structural` | **native** since B3: ast-grep over the scoped files whose language has a linked grammar (`server_status.tiers.structural.grammars`), `route.tier: "structural"`, deterministic order and no `score`. Where only *some* scoped files have a grammar the tier still answers natively for those, but the files it could not parse were never opened — so the result is **`exhaustive: false`** with `meta.degraded` naming the uncovered languages and a hint routing them to `content`. `data.coverage` counts the caller's whole scope, not the grammared subset: narrowing the denominator would report `complete: true` over files nothing read. (`meta.partial`/`stoppedAt` stay clear — this is a coverage gap, not a truncated prefix.) Degrades wholesale only when *no* scoped file has a grammar or the pattern compiles for none — then strict **literal** search on the longest metavariable-free fragment (min 3 chars); no usable fragment ⇒ valid empty result, never an error (invariant 7) | `null` only on a **fully covered** native answer; on a **partially covered** one, `"structural answered natively for <covered langs>; scoped files in <uncovered langs> have no shipped grammar and were not searched"`; on a fallback, `"structural tier has no grammar for this scope (this build parses <grammars>); searched literally for '<fragment>'"` (or `"…; the pattern had no literal fragment"`) | on partial coverage, a retry naming the uncovered languages and the pattern's **literal fragment** as the `content` query (the pattern itself cannot be searched literally — its metavariables match nothing); on zero native matches, that a pattern matches the whole shape of a node. Write the pattern for the construct itself. Include the modifiers. In C# a member pattern matches: `public void $NAME($$$) { $$$ }` finds a method. Naming one member inside a type body matches only a type whose body is exactly that member, so write the pattern for the member alone. |
| `semantic` | **native** since B4.2 when a model is installed and `semantic.enabled` is set: **hybrid retrieval** over the `vectors/` index — embedding search fused with a BM25 index over the same chunks by reciprocal rank. `route.tier` is **`hybrid`** when the lexical leg shaped the page returned and `semantic` when only the embeddings did (an index still rebuilding its lexical half, a query reaching no indexed term, or a scope/page holding no lexical hit). Ranked with `score`, `exhaustive: false`, each match a chunk `{path, line, endLine, preview}` (no `column`/`symbol`/`nodeKind` — it is line-granular). Chunks follow **declaration boundaries** (a whole function/type, with the doc comment and attributes immediately above it) where a shipped grammar covers the file (B4.4), and fixed line windows elsewhere; purely organizational wrappers (`namespace`, `mod`) are opened into their members rather than embedded whole. **Machine-generated files are not embedded at all** — lockfiles, vendored trees (`vendor/`, `third_party/`, `node_modules/`), minified bundles, source maps, and generated sources (`*.designer.cs`, `*.g.cs`, `*.pb.go`, `*_pb2.py`, `*.generated.*`). They have no grammar, so the line-window fallback would turn one lockfile into hundreds of large near-identical chunks that sit a mediocre distance from *every* query, crowding out real answers and compressing the score range until ranking carries no signal (measured at 0.590–0.601 across unrelated documents). The exclusion is **semantic-tier-only**: those files remain fully covered by lexical and structural search and by the symbol outline, so a zero semantic hit on one is not a coverage claim about the file Degrades when the tier is unavailable (opted out, no model yet, or index still building) to lexical **fuzzy** content (ranked, `score`, `exhaustive: false`) | `null` on a native answer; on a fallback, `"semantic tier unavailable: <reason>; answered lexically"`, where `<reason>` is the same step `server_status` reports | on a fallback, suggest splitting into keyword `content` queries |

The structural hint says to write the pattern for the construct itself. An earlier version said to wrap a nested construct in its enclosing one. Measurement disproves that rule. In Rust `fn $NAME(&self) { $$$ }` matches a method, and the wrapped `impl $T { fn $NAME(&self) { $$$ } }` matches nothing.

C# members match now. They did not before, and the cause was that ast-grep parses a pattern on its own: a C# member is not valid at the grammar's root, so `public void $NAME() { $$$ }` was read as a top-level statement and matched no declaration in any file. Such a pattern is now also compiled inside the smallest type that can hold it, and the standalone reading is kept beside the wrapped one — wrapping is an addition, because a type pattern and a bare expression each mean something different inside a class body.

A zero-hit strict query never silently falls back to fuzzy in any slice; the router may only *suggest* the fuzzy retry via `hints` (same rule as the fff-grep override above).

### Linked grammars and their symbol kinds

`structural` and `symbols` need a linked tree-sitter grammar; `files`, `content`, and `semantic` do not and work in any text file. `scout_lexical::language_of` recognizes about thirty language tokens for the `language` field and `scope.languages` filtering, but only these eight have a grammar compiled in:

| Grammar | Extensions | Symbol kinds |
| --- | --- | --- |
| rust | `.rs` | function, method, struct, enum, trait, type, module |
| typescript | `.ts` `.mts` `.cts` `.tsx` | function, method, class, interface, enum, type, namespace |
| csharp | `.cs` | function, method, class, struct, interface, enum, type, namespace, property, event |
| javascript | `.js` `.mjs` `.cjs` `.jsx` | function, method, class |
| python | `.py` `.pyi` | function, method, class |
| go | `.go` | function, method, struct, interface |
| java | `.java` | method, class, interface, enum |
| ruby | `.rb` | function, method, class, module |

`.tsx` is parsed by the TSX dialect of the TypeScript grammar; `.jsx` is native to the JavaScript grammar, so neither is a separate entry. Kind coverage is deliberately uneven — a kind appears only where the language has the concept, so `property`/`event` are C#-only and `trait` is Rust-only.

**This table is not maintained by hand.** `scout_structural::capabilities()` is the single declaration of grammars, extensions, and kinds; `supported_grammars()` (and therefore `server_status.tiers.structural.grammars` and every degradation message) is derived from it, and the MCP handshake interpolates both the grammar list and the per-grammar kinds rather than restating them. A test parses a fixture per grammar through the real outline and asserts the kinds produced are **exactly** the documented set — so a kind added to `symbols::extract` without being declared, or declared without working, fails the build. Anything above that goes stale is therefore a copy error in this file alone, not a divergence in the product.

### `find` — output schema

```jsonc
{
  "query": "watcher debounce",
  "route": { "target": "content", "match": "literal", "tier": "lexical" },
  "exhaustive": true,            // strict scans: true unless meta.partial (see completeness contract); ranked fuzzy/semantic: always false
  "matches": [
    {
      "path": "products/dotnet/glider/src/Glider/Services/FileWatcherService.cs",
      "line": 84, "column": 17,        // 1-based; omitted for target=files
      "endLine": 84, "endColumn": 25,
      "preview": "…debounce window elapsed…",   // trimmed line/span text, never whole files
      "matchSpans": [[10, 18]],        // offsets into preview, for highlighting
      "language": "csharp"
      // no "score": strict and structural routes carry none. Lexical-fuzzy/semantic routes add
      // "score": 0.92 and set exhaustive:false. A structural match adds "nodeKind": the grammar
      // kind of the node it matched (e.g. "function_item") — a pattern can match any node, not
      // just a named declaration, so the tier reports the kind rather than inventing a symbol.
      // "symbol": {name, kind, container} is added per match ONLY when a native symbol tier
      // answers (route.tier "lsp", or "treesitter" for the B3.1 outline) — the lexical
      // degradation of target=symbols omits it (absent here: this is a content route).
    }
  ],
  "paging": { "skip": 0, "take": 50, "total": 17, "totalIsFloor": false, "returned": 17, "hasMore": false },
  "hints": [
    "csharp workspace detected and glider is installed: for references/rename use glider find_references / rename_symbol"
  ],
  "scope": { "root": "/Users/me/code/main" }   // the workspace actually searched; see below
}
```

`paging` extends glider's shape (`skip`/`take`/`total`/`returned`/`hasMore` — `total` is always a number, counted before paging) with one field: `totalIsFloor: true` means counting stopped short and `total` is a lower bound, not the full count. Floored-count state lives here, never encoded into `total` itself, so the field stays numerically comparable.

Only the **ranked** tiers set it: fuzzy stops at `limits.fuzzy-pool` and semantic at its own candidate bound, so their totals really are lower bounds. **The exhaustive tiers never set it.** A strict search counts every match in every file it reads, so its `total` is exact — including when a stop cut the scan short, where the exact count of the prefix it did read is reported and `data.coverage` says how much of the scope that was. `limits.strict-count-cap` used to bound this and no longer does anything; a config that still sets it starts normally and is told so in `server_status.obsoleteSettings`.

`scope.root` is the workspace root this call searched, byte-identical to `server_status`'s `root` (forward slashes on every platform). It is present on **every** successful answer, not only empty ones. One instance indexes one root, and a strict scan over the wrong root returns `success: true` with `matches: []` and complete coverage — indistinguishable, without this field, from the code genuinely not existing. Echoing it at the point of use is what stops a mis-rooted server from producing a confident false negative; the name mirrors the request's own `scope` argument, inverted — the argument says what to narrow to, the response says what was actually searched. Error responses carry `data: null` and so omit it, which is safe: a failure is loud, and it is the confident empty *success* that misleads.

The `hints` array implements the spec's "name a follow-up" requirement: a truncated scan says so, a degraded tier names what it could not cover, and a zero-hit strict search says which retry would widen it. Every zero-hit hint — strict and structural alike — also names the searched root and the in-scope file count, so the caller does not have to reach for `server_status` to tell "not here" from "not anywhere". It names no other server. Scout detects siblings (`server_status.siblings`) but does not route to them — a server's own prompt is the wrong place to decide which server should have answered.

### Fuzzy vs strict search

Two contracts, both first-class, distinguished by `match` and reported via `exhaustive`:

| | Strict (`literal`, `regex`, `word`) | Fuzzy (`fuzzy`) |
| --- | --- | --- |
| Semantics | grep: every match in scope, disk ground truth | subsequence match, ranked top-N |
| Completeness | exhaustive within scope; `exhaustive: true` **unless `meta.partial`** (then `false`) | never exhaustive; `exhaustive: false` |
| Ordering | path, then position (deterministic) | score desc: match quality + frecency boost |
| `score` field | absent | present (lexical-fuzzy and semantic tiers) |
| Use case | audits, refactor prep, counting, "find all X" | exploration, "that file about retries", symbol lookup |
| Backend | `fff-grep` literal/regex engines; **path index for candidate selection, disk for content** | fff SIMD fuzzy matcher + frecency over the resident path/content index |

Two scoping notes. First, this split deliberately refines the product spec's lexical requirement: **ranking and frecency apply to the fuzzy mode; strict modes trade ranking for exhaustive, deterministic `rg`-parity** — an audit consumer must be able to replay the ordering, and a relevance-shuffled "find all X" is worse at its job. The [scout spec](../scout.md) states the same split. Second, the fuzzy column describes **lexical-fuzzy (and semantic) answers**: a `symbols` query answered by the LSP tier (`route.tier: "lsp"`) preserves the language server's own result order and carries **no `score`** — there is no fff score to report and scout does not fabricate one; invariant 5 is scoped accordingly.

**Completeness contract — what `exhaustive: true` promises.** The resident index is authoritative for the *set of files in scope* (the path index tracks every non-ignored file). It is **not** assumed authoritative for *content*: fff's in-memory content index may skip files that are large, binary-ish, or not yet indexed after a change. So a strict scan enumerates candidate files from the path index and then reads content from **disk** for any file the content index does not fully cover. "Cover" is **stat-validated, not watcher-dependent**: for each candidate the scan compares the file's current `mtime`/size to what the content-index entry recorded, and reads from disk on any mismatch (or when the file is uncached). It never trusts cached content merely because the watcher has not yet reported a change — an edit whose OS event is still in flight fails the stat check and is read from disk. Concretely, `exhaustive: true` may be set only when every in-scope file was matched against — from the content index only where its recorded stat still matches disk, from disk otherwise. If any in-scope file cannot be read or the scan is cut short, the result is `exhaustive: false` + `meta.partial: true`. This is what makes invariant 3 (parity with `rg` over the same scope) hold, and what lets invariant 6 promise a just-edited file's new text to a strict `find` independent of watcher timing. The per-candidate stat is far cheaper than `rg`'s unconditional full read, so the resident index still pays off (it saves the directory walk and ignore parsing, not the freshness check).

One behavioral override: `fff-grep` auto-falls-back from zero-hit literal search to fuzzy. Scout **disables that fallback for strict modes** — a strict query that finds nothing returns an honest empty result (invariant 3 depends on it); the router may *suggest* a fuzzy retry via `hints` instead.

Strict results must never be silently truncated: if a limit or timeout cuts the scan, `meta.partial: true` and `exhaustive: false` are both set. Fuzzy ranking may use frecency (recently/frequently opened results rank higher); frecency data lives under `.glider/scout/` and never leaves the machine.

### `server_status` — output (data)

```jsonc
{
  "version": "2.0.0",                                 // the build answering, same constant as --version and serverInfo
  "root": "C:/repo", "indexedFiles": 48210, "indexRevision": 41823,
  "watcher": { "active": true, "pendingChanges": 0 },
  "tiers": {
    "lexical":    { "available": true },
    "structural": { "available": true, "grammars": ["rust", "typescript", "csharp", "javascript", "python", "go", "java", "ruby", "markdown"] },
    "semantic":   { "available": false, "state": "building", "reason": "building the semantic index", "percentComplete": 62.5, "etaSeconds": 90 },
    "lsp":        { "available": true, "servers": [ { "language": "rust", "server": "rust-analyzer", "state": "running" } ] }
  },
  "siblings": { "glider": true, "tglider": false },   // detected compiler-grade servers
  "storeBytes": 18300000,
  "license":   { "tier": "free", "plan": null, "expiresAt": null, "offlineGraceDaysRemaining": null },
  "telemetry": { "enabled": true }
}
```

`version` names the build that is answering. The MCP handshake reports the same constant in `serverInfo`, but a client that only calls tools never sees the handshake, and an old binary on `PATH` against a new checkout otherwise presents as a tool description that lies about what it does. The two are pinned against `CARGO_PKG_VERSION` together so they cannot disagree.

`tiers.semantic.reason` is load-bearing while the tier is coming up: bring-up is asynchronous, so the reason names the step (`turned off (the default; pass --semantic or set semantic.enabled = true to enable)`, `downloading the embedding model (one-time setup)`, `loading the embedding model`, `building the semantic index`, or a failure) and lets a client distinguish "not ready yet" from "misconfigured" rather than seeing a bare `available: false`.

Alongside `reason`, `tiers.semantic` carries a machine-readable `state` — one of `disabled | building | ready | degraded` — collapsing the finer bring-up phases into four. While the index is *building* it adds `percentComplete` and `etaSeconds`, computed from measured byte throughput (an 82 MB/h prior refined by observed progress). `find` carries the same object inline as `meta.semantic` when a query asked for the semantic tier. An agent then decides whether to wait on the build or take the lexical answer, with no second call. These fields are additive: `available`, `reason`, and the cold-build `progress { examinedFiles, workspaceFiles }` are unchanged.

The tier reports `available: false` until its index **covers the workspace**, not merely until the model loads. The engine is published early so watcher edits reach it during the cold build, but routing waits: an index holding a fraction of the repo would answer a natural-language query by omission — indistinguishable from "this code does not exist here" — where the lexical fallback would have answered it. "Covers the workspace" is a **persisted fact, not an inference**: a warm that runs to completion stamps a `warm-complete` marker naming the store version it certifies, written only after the store it describes is safely on disk. A store that reloads with that marker answers immediately, with the warm reconcile merely catching up on edits made while the process was down. Anything else — a first run, a model/chunker change that discarded the store (see the versioning note below), or a cold warm interrupted *after* a periodic flush left a partial store behind — waits out the warm. Non-emptiness would not be enough: an interrupted warm leaves a populated store that covers only a fraction of the repo, and trusting it would answer from that fraction while reporting complete results.

**Idle eviction.** After `semantic.idle-evict-minutes` with no semantic query (default 30, `0` disables), Scout drops the resident index — and the embedding model it holds — to free memory. The on-disk store is kept. Scout is single-resident, so there is no cross-root budget to balance: this is the one resident index reclaiming its own RAM. The tier then reports a distinct evicted `reason` and the four-state `state` stays `building` (no fifth state). The next semantic-intent `find` flags a re-warm and answers lexically with an ETA. That intent is an explicit `target:semantic`, or an `auto` query that would have routed there — so the default NL path re-warms an idle tier rather than degrading permanently. The warmer then re-opens the store, which is embed-free when content hashes match. Re-warm **verifies the model is present and never downloads**. So `find` never becomes a transitive network trigger, and the "only `load` and `send_feedback` reach the network" contract holds. The drop is ordered like a reload. The slot releases the engine first, so no new apply starts. Any in-flight apply is then waited out and the store persisted before the last reference falls. So a re-warm never re-opens a store a stale writer still holds.

These two fields have **different B1 timelines**, deliberately. `telemetry` is **live in B1**: scout ships telemetry from its first release (per the telemetry spec's rollout), so `telemetry.enabled` reflects the real opt-out state, not a stub. `license` reports a constant shape. It reads no key and never expires. `telemetry` reports only whether telemetry is enabled: the telemetry spec's transport is fire-and-forget with network errors swallowed, so there is no reachability signal to report and none is invented. Note the sibling products currently expose flat variants of this state (glider: a top-level `telemetryEnabled` bool, no license object; trace: top-level `releaseDate`/`expiresAt`/`daysUntilExpiration`); scout adopts the spec-required field set as nested objects rather than copying either flat shape — the *state* is portfolio-consistent, the shape is scout's schema.

### `sync` — input / output (data)

```jsonc
// input
{ "full": false }        // false (default): flush pending watcher batches now; true: full re-scan + rebuild
// output data
{ "flushed": 12,               // pending file changes applied to the index
  "rescanned": false,          // true when full:true walked the whole tree
  "indexRevision": 41824 }     // the generation callers can now expect to read
```

`sync` is `readOnlyHint: false` (its purpose is to mutate the index). It is rarely needed by agents because every query self-flushes via the freshness gate; it exists for the explicit `full` rebuild and for tests that assert a known `indexRevision`.

### LSP navigation tools (B6)

Five of the six take a **position anchor** as input (mirroring LSP's addressing); `get_symbols` is the exception — its input is a file path or a name query, not a position. Outputs are **not** uniform — four shapes, because a hover result, a call-hierarchy result, and a symbol outline are not lists of locations for one symbol. Sharing one "locations" schema across all six would either drop each tool's core data or smuggle it in undocumented fields.

```jsonc
// shared position-anchored input (goto_definition, find_references, find_implementations, get_call_hierarchy)
{ "path": "src/api/handler.py", "line": 42, "column": 17,   // 1-based
  "skip": 0, "take": 100, "pathStyle": "relative" }
// get_hover — input: position anchor only; returns a single result, so no paging params
{ "path": "src/api/handler.py", "line": 42, "column": 17, "pathStyle": "relative" }
// get_symbols — input, document-outline form: all symbols in one file
{ "path": "src/api/handler.py", "pathStyle": "relative" }
// get_symbols — input, workspace form: search symbols by name across the workspace
{ "query": "handle_request", "skip": 0, "take": 200, "pathStyle": "relative" }
```

`get_symbols` has two mutually exclusive modes: supply `path` for a document outline, or `query` for a workspace-symbol search. Exactly one key must be **present** — neither is nullable, and `oneOf` presence is the rule (an absent key means absent, not `null`). Supplying both, or neither, is an error.

**Shape A — locations of one symbol** (`goto_definition`, `find_references`, `find_implementations`): the anchored symbol, and where it is defined/referenced/implemented:

```jsonc
{ "symbol": { "name": "handle_request", "kind": "function", "container": "ApiHandler" },
  "locations": [ { "path": "...", "line": 10, "column": 5, "preview": "def handle_request(...)" } ],
  "paging": { "skip": 0, "take": 100, "total": 1, "totalIsFloor": false, "returned": 1, "hasMore": false },
  "hints": [ ] }
```

**Shape B — hover** (`get_hover`): contents and the hovered range, not a location list:

```jsonc
{ "symbol": { "name": "handle_request", "kind": "function" },
  "hover": { "signature": "def handle_request(req: Request) -> Response",
             "documentation": "Handle an inbound API request.",
             "range": { "line": 42, "column": 5, "endLine": 42, "endColumn": 19 } },
  "hints": [ ] }
```

**Shape C — call hierarchy** (`get_call_hierarchy`): incoming and outgoing call items, each with its own call sites:

```jsonc
{ "item": { "name": "handle_request", "kind": "function", "path": "...", "line": 42 },
  "incoming": [ { "from": { "name": "route", "path": "...", "line": 10 },
                  "callSites": [ { "line": 15, "column": 9 } ] } ],
  "outgoing": [ { "to": { "name": "validate", "path": "...", "line": 88 },
                  "callSites": [ { "line": 44, "column": 12 } ] } ],
  "paging": { "skip": 0, "take": 100, "total": 2, "totalIsFloor": false, "returned": 2, "hasMore": false },   // over incoming+outgoing edges
  "hints": [ ] }
```

**Shape D — symbol list** (`get_symbols`): many distinct symbols, each carrying its own identity and location — a single top-level symbol cannot represent an outline:

```jsonc
{ "symbols": [ { "name": "handle_request", "kind": "function", "container": "ApiHandler",
                 "path": "src/api/handler.py", "line": 42, "column": 5,
                 "preview": "def handle_request(req: Request) -> Response" } ],
  "paging": { "skip": 0, "take": 200, "total": 58, "totalIsFloor": false, "returned": 58, "hasMore": false },
  "hints": [ ] }
```

`skip`/`take` on the input page Shape A's locations, Shape C's combined incoming+outgoing edge list, and Shape D's symbols; `paging` is the same glider-shaped object as `find`'s, so truncation is always visible and the next page always requestable. `get_hover` returns a single result and takes no paging.

Scout deliberately has **no `symbolKey`**: stable symbol identity across edits requires compiler-grade resolution and is the job of glider and tglider. Scout's anchors are positions plus human-readable `symbol` descriptors. A result that needs safe mutation is handed to a compiler-grade server by whoever drives the agent; scout reports what it found and does not nominate the next tool.

## How the LSP tier composes with the fff/lexical layer

LSP is not "integrated into fff" — they stay separate backends with four composition points, all owned by the router and `scout-lsp`:

1. **Symbol routing.** `find target=symbols` (explicit, or `auto` resolving to symbols) **is a precise query and triggers spawn** — it does not merely use an already-running server. It resolves the target languages from `scope.languages` if given, else from the census restricted to the query's in-scope files, and spawns the applicable servers (composition point 2) before answering, so the *first* symbol search in a fresh session still gets LSP results rather than silently degrading. It then prefers LSP `workspace/symbol`, falling back to a tree-sitter symbol outline (B3.1), then lexical fuzzy over identifiers, only when a server is genuinely absent (not merely un-spawned). The response's `route.tier` says which answered, and `meta.degraded` is set only on a real fallback.
2. **Language census → lazy spawn.** The lexical index already knows every file's language and counts. `scout-lsp` uses that census to decide which servers are worth discovering, and spawns a server on the first **precise** query for its language (a position-anchored nav call, or a `target=symbols` search per point 1) — never at startup. "Lazy" means "not before the first precise query," not "only if already running."
3. **Candidate narrowing.** Where a server is missing or slow, lexical search pre-narrows candidate files (e.g. references fallback = strict word-match on the identifier, flagged `degraded: "lsp unavailable; lexical approximation"`). Precision degrades; availability doesn't.
4. **Sibling skip.** When `glider`/`tglider` is detected (`server_status.siblings`), scout does not stand up an LSP backend for C# / TS-JS at all — that is the adr-005 resource rule. Detection changes **spawn** behavior, not **answer** behavior: navigation and symbol requests for those languages still answer through the best remaining tier (tree-sitter outline / lexical approximation per composition point 3, flagged `meta.degraded`). Scout never returns a hint-only refusal for a language it covers, and no longer names another server as the upgrade — what it cannot do it says plainly, and which tool goes next is the agent operator's call.

Server lifecycle in `scout-lsp`: a static registry of known servers per language (rust-analyzer, gopls, pyright/pylsp, typescript-language-server, clangd, jdtls, …) → discovery on `PATH` (plus user config override in `.glider/scout/config.toml`) → lazy spawn → LSP client over stdio → capability cache → idle shutdown after a configurable TTL. Watcher events are forwarded as `didChangeWatchedFiles` so servers stay coherent with the index. Any server crash or timeout degrades that language to lexical; it never fails the tool call.

## Watcher and index freshness

Reuses the debounce/batch/operation-gate design proven by the .NET and TS watchers (Track A3):

- `notify` crate for OS events, delivered **immediately** into scout's own pending-change set — the debounce/coalescing that follows is scout's, in-process, and paces only *background* index flushes; it never sits between a delivered OS event and the pending set. (This is why scout does its own batching rather than gating delivery behind a debouncer that would hold events for the window.)
- **Freshness gate:** a query does not wait for the debounce window — it **force-drains the entire pending set and applies it before reading**, so every OS event delivered before the query is reflected (the analog of glider's `BeginFreshReadAsync`; debounce due-ness governs background flushes only). `meta.indexRevision` exposes the generation actually answered from. The one window no in-process design can close is OS→watcher *delivery* latency; for that, invariant 6 leans on the strict tier's disk read (below).
- Full rescans happen only on startup or explicit `sync {full: true}`; steady state is incremental — a debounced batch re-walks only the directory subtrees it touched (rooted at the workspace root, so nested `.gitignore`/overrides/hidden policy match the full walk exactly) and splices the result into the sorted membership, and that apply runs on a background thread off the query's latency path.
- Ignore semantics: `.gitignore`, `.ignore`, global git excludes — via the `ignore` crate, matching ripgrep's behavior so strict search agrees with what developers expect from `rg`, with **two** deliberate deviations:
  1. Because scout is an always-on indexer with no interactive `--hidden` escape, it **indexes non-gitignored hidden files by default** (`.github/`, `.vscode/`, `.env.example`) — `.git`/`.glider` stay excluded, `.gitignore` still applies, and `index-hidden = false` restores rg's default. Strict `rg`-parity is then measured against `rg --hidden`.
  2. Scout honors the repository's **`core.ignorecase`**, which rg cannot: rg never reads git config. Git stamps the key into repository-local config at `init`/`clone` — `true` on Windows and on a case-insensitive macOS volume — and thereafter folds case when matching ignore patterns, so a `.gitignore` reading `packages/` excludes a `Packages/` directory. A case-sensitive scout indexed 105 MB of restored NuGet packages that git had ignored, in every tier (issue #287). The setting is detected once at load (never per watcher batch — `walk_subtrees` rebuilds a walker for each one) and `gitignore-case-insensitive` overrules the detection in either direction. `server_status.membership` reports the resolved value and its source, because the failure mode is otherwise invisible.

  The deviations share a rationale: rg is a foreground tool a person points at a directory, while scout is a resident index whose `indexedFiles` asserts a count *for the repository*. Where the two claims conflict, scout matches the repository.

## Storage

All **workspace-scoped** state scout writes lives under `.glider/scout/` (a sibling of `.glider/glider-trace/` inside the shared `.glider/` root, per spec):

```text
.glider/scout/
├── index/        # lexical path index + frecency data
├── vectors/      # B4 embedding + BM25 indexes
└── config.toml   # optional user overrides (LSP servers, ignore additions, index-hidden,
                  #   gitignore-case-insensitive, limits, [semantic])
```

**The `vectors/` store is versioned by `model:dim:scheme`** (plus the exclusion filter, when one is configured), and a mismatch on open discards it and re-embeds from scratch. All of them describe what the stored vectors *mean*: the model and dimension fix the vector space, and the chunking `scheme` (`line` for fixed windows, `decl` for declaration boundaries) fixes what each vector summarises. Freshness is otherwise keyed on file content hashes, which cannot see any of it — so without the version an unchanged file would be skipped forever and keep serving vectors from the old scheme. The cost is deliberate and one-time: upgrading to a release that changes the model or the chunker re-embeds the workspace once, during which the tier reports `available: false` with reason `building the semantic index` and `find` answers lexically.

**The lexical half is a separate file with its own version.** `sparse.bin` is versioned by `tokenizer:scheme` (again plus the filter when set) rather than by the model, so a tokenizer change rebuilds only it — a re-chunk, never a re-embed, which is the expensive half. The two files are one generation even so: `files` is rebuilt from the vector store alone, so a lexical index written beside a store of a different generation holds records nothing can later prune. A save that cannot write both therefore deletes `sparse.bin`, and the next start rebuilds it. A store with no `sparse.bin` is the ordinary pre-hybrid case and takes that same path. **Only the error path enforces this.** Two scout processes on one workspace whose saves both succeed, or an exit between the two writes, still pairs files from different generations — both pass their own version check, and the surplus lexical records are then unprunable. Closing that needs a generation stamp in both files or one atomic publish; it is recorded, not fixed.

**A rebuilt lexical index does not answer until it is complete.** A store written before hybrid, or one whose tokenizer version moved, opens with a complete dense index — warm marker intact, so `warming` is false and the tier answers at once — beside an empty lexical one the reconcile fills in batches. Fusing during that window would rank against a corpus still arriving, while `partial` reports false because the dense half really is complete. The lexical leg is therefore withheld until a reconcile has examined every in-scope path: until then `route.tier` is `semantic` and the answer is the one that store gave before hybrid existed. A **cold** store needs no such gate, because `warming` already says neither leg covers the workspace.

There is one write location outside the workspace: **shared product state** — the install id and offline telemetry spool of the reused telemetry/licensing model — lives under the user-level `~/.glidermcp` (matching the other products, per the telemetry spec), not in the workspace tree. That is deliberate: it is per-user, not per-workspace, and must survive across repos. So scout has two durable write roots — `.glider/scout/` (workspace state) and `~/.glidermcp` (shared install/telemetry state) — plus exactly one sanctioned one-time write outside them, the git exclude entry below. None of the three is workspace source.

**Self-exclusion is a precondition of the first workspace write, not an assumption.** Arbitrary repos do not gitignore `.glider/`, so scout must guarantee its state never dirties the user's worktree rather than relying on the repo already ignoring it. Before the first write to `.glider/scout/` in a git workspace, scout appends a `.glider/` entry to the repository's local exclude file, **resolved through the git directory** (the equivalent of `git rev-parse --git-path info/exclude`) — never the literal path `<root>/.git/info/exclude`. The distinction is load-bearing: in linked worktrees and submodules, `.git` at the root is a *file* containing `gitdir: …`, so the literal path fails with ENOTDIR; the real exclude file lives in the common git dir and is shared across all worktrees, which also means one entry covers every worktree of the repo. The entry is local and uncommitted; it touches no tracked file. Outside a git repo, untracked `.glider/` state is harmless and no exclude is written. A read-like `find` therefore never appears in `git status`. That — plus never opening a tracked file for write — is the read-only mandate's precise boundary, pinned by invariant 1.

## npm distribution contract

The binary is the product; npm is packaging (adr-005). The package layout follows the esbuild/biome model:

- **`@glidermcp/scout`** — the wrapper users install. `bin.scout` points at `bin/scout.js`, a thin Node shim that resolves the platform binary and `spawn`s it with `stdio: "inherit"`, forwarding argv, exit code, and signals. Resolution order: the `SCOUT_BINARY_PATH` env override first (so dev/test can force a locally built or patched binary even when a platform package is installed) → `require.resolve("@glidermcp/scout-<platform>-<arch>/bin/scout[.exe]")` → an actionable error naming the platform and the known npm optional-dependencies lockfile pitfall. No postinstall scripts.
- **`@glidermcp/scout-<os>-<arch>`** — one package per platform, named with Node's `process.platform`/`process.arch` vocabulary, each declaring `os`/`cpu` fields and shipping exactly the native binary (+ LICENSE/README). B1 matrix: `linux-x64` (musl, static), `linux-arm64` (musl, static), `darwin-x64`, `darwin-arm64`, `win32-x64`.
- The wrapper lists all platform packages as **`optionalDependencies` pinned to the exact same version**; a release stamps one version across the wrapper, the five platform packages, `Cargo.toml`, and `.mcp/server.json` — mixed-version installs are unrepresentable.

## Milestone mapping

| Slice | This doc's parts that become real |
| --- | --- |
| B1 | process model, `scout-core`/`scout-lexical`/`scout-server`, `find` (files+content; fuzzy+literal+regex+word), `server_status` (telemetry **live**, license reserved/stubbed to free tier), `sync`, watcher, git self-exclusion, telemetry client + version-expiry check, `.glider/scout/index` |
| B2 | sibling detection in `server_status.siblings`. (A routing rule shipped in all three servers' instructions here, and the glider/tglider `search_text` delegation with it; both were later removed — adr-007.) |
| B3 | `find target=structural` answered by `scout-structural` (ast-grep patterns; rust/typescript/csharp grammars linked in) |
| B3.1 | tree-sitter symbol outline on those same grammars answering `find target=symbols` (`symbol:{name,kind,container}`, `route.tier: "treesitter"`); `get_symbols` reuses the same backend once B6 ships that tool |
| B3.2 | eight grammars linked — adds javascript, python, go, java, ruby to both the structural and the symbol-outline tiers (`server_status.tiers.structural.grammars`) |
| B4 | `find target=semantic`; `vectors/` store; retrieval spine |
| B6 | `scout-lsp`, the six navigation tools, sibling skip, candidate narrowing |

## Invariants (test oracles)

1. **No tool call ever writes to workspace source.** Scout's writes are confined to `.glider/scout/` (workspace state), `~/.glidermcp` (shared install/telemetry state), and the one-time git exclude entry resolved via the git dir; any code path that opens a tracked workspace file for write is a bug.
2. **`success: true` + empty `matches` is a valid zero-result answer**; `success: false` is reserved for operation failure.
3. **A strict search with `exhaustive: true` found every match in scope, reading content from disk for any file the content index does not fully cover** — verifiable by diffing against `rg` on the same query/scope, including large/uncached files.
4. **A truncated strict search always sets `meta.partial: true` and `exhaustive: false`** — never silent truncation. `paging.total` stays numeric and exact for the prefix that was read; `data.coverage` reports how much of the scope that prefix was.
5. **Lexical-fuzzy and semantic results are ranked and carry `score`; strict results are position-ordered and carry none; LSP-answered results (`route.tier: "lsp"`) preserve the server's ordering and carry none.** The semantic tier's `score` is **not a similarity**: it is `1/(60 + rank)` summed over the legs that ranked a chunk, on both the `hybrid` and `semantic` routes. So it is bounded at `0.0333`, means the same in every query, and above `0.0167` proves both legs found the result — while a lower value proves nothing either way, since two legs ranking near position 100 also sum below it. Lexical-fuzzy `score` is fff's own score plus an initialism bonus. The bonus applies only to a query written as an acronym: 2-8 characters, capitals, digits allowed, no separators (`LRS`, `API`, `2FA`). It adds 2000 when the candidate's name or its word-initials begin with the acronym. It adds 1000 when the acronym appears further in. Both dominate the raw fuzzy score, which sits in the tens. So an acronym decides the ordering, and fff's score breaks ties. Any other query adds nothing and keeps fff's order exactly. The bonus is part of the reported `score` rather than a separate sort, so a caller that sorts by `score` reproduces the order it was given.
6. **A query answered after a file change reflects that change** (freshness gate), two cases: (a) editing an **already-indexed** file then strict-`find`ing the new text sees it **regardless of watcher timing** — strict search stat-validates each candidate against the content-index record and reads disk on any mismatch (the completeness contract), so an edit whose OS event is still in flight is caught by the stat, not hidden by a stale cache; (b) for a **newly created** file or a fuzzy/content-index answer, the gate force-drains every OS event *delivered* before the query, so once the watcher has delivered the create the file is visible — without calling `sync`. The one window not closed synchronously is a brand-new file whose create event has not yet been delivered (fuzzy/new-file path only; the debounce is bypassed, so it is delivery latency, not the quiet period).
7. **A missing tier degrades, never errors:** with no LSP server present, `find target=symbols` still answers (lower tier) and sets `meta.degraded`.
8. **When a sibling compiler server is detected, scout spawns no LSP backend for that language, yet still answers** — requests for it route through lower tiers per invariant 7. Hint-only refusals are a bug.
9. **Every `find` response echoes the resolved route** (`data.route`), so `auto` behavior is observable and testable. (Non-search tools — `server_status`, `sync`, LSP nav — have no route and are exempt.)
10. *(Retired — `remember`/`recall` moved to the standalone `keep` knowledge server; scout no longer stores knowledge entries.)*
11. **`sync`, `load`, `unload`, and `send_feedback` are annotated `readOnlyHint: false`** (deliberate writes: a `sync` index mutation, a `load`/`unload` repoint or drop of resident state, and a `send_feedback` publication); every other tool is `readOnlyHint: true`, and a query tool's derived-cache refresh does not count as a mutation for consent.

## Fuzzy pagination

Fuzzy pagination uses a saved result set and returns `next.continuationToken` in compact mode.
Full mode returns the token in `data.continuationToken`.
Later pages retain the original results after file edits.
Pass the token with the same query, scope, and presentation options.
Do not combine it with `skip`.
You can change `take` and `responseDetail`.

A new query without the token creates a new ranking.
The cache retains at most 32 snapshots and 32 MiB of serialized results per loaded workspace.
Snapshots expire two minutes after creation.
Expiry, eviction, and workspace reload require a restart without `continuationToken`.
A candidate cap or shared time budget can leave results outside the snapshot. The default fuzzy budget is three seconds; --find-budget overrides it.
Narrow the scope to find those results.

Snapshot pages need no watcher because they preserve their original matches.
Incomplete indexes and results above the cache limit have no continuation token.
The response includes recovery guidance in those cases.
Strict scan tokens retain their existing rules and are refused after index changes.

## Live page validation

Strict, structural, and symbol page identities include fingerprints of the content each scan reads. A disk edit changes the identity before watcher delivery. Strict scan resumes also verify the earlier prefix. That verification has a separate time budget equal to limits.find-budget-ms. A changed prefix or an exhausted verification budget requires a restart.
