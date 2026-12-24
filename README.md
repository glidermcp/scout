# Scout

> **Scout is frozen.** Development stopped in December 2026. There are no further releases, fixes, or support.
> The last version keeps working: it has no expiry date, sends no telemetry, and is under the MIT license.
> This repository holds the source of the last version. Issues and pull requests are not monitored; fork it if you need changes.

Scout gives coding agents local repository search through MCP. Find text, files, declarations, and code patterns, or ask questions with optional semantic search. It searches across languages and keeps its index current as files change.

Install the native binary through npm, Homebrew, or the install script. See the package README for setup and a short product overview. This document contains the detailed tool and development reference.

Scout never mutates workspace source. Its only writes are `.glider/scout/` (workspace index state), `~/.glidermcp` (shared per-user models and embedding cache), and a one-time git exclude entry that keeps `.glider/` out of `git status`.

## Response format

All tools accept `responseDetail: "compact"` (default) or `responseDetail: "full"`.
Compact search returns only the useful result and actionable state:

```json
{"root":"/repo","complete":true,"matches":[{"path":"src/cache.rs","line":42,"text":"fn invalidate_cache() {"}]}
```

`complete` means exhaustive scan coverage. It does not mean the final page.
`reason: "ranked"` identifies a ranked result, rather than an interrupted scan.
An empty scope includes zero coverage counts, even when complete is true.
Automatic or changed routes remain explicit. Partial scans retain coverage, degradation, and recovery hints.

An omitted column means column 1. Full mode retains language tags, highlight spans, and single-line end positions.
Compact mode retains declaration and multiline extents.

`next` supplies replacement arguments for the same query and scope.
Replace `skip` with `continuationToken`, or vice versa.

Offset pages include an opaque `pageIdentity`, including the last page.
It includes file edits, workspace loads, server restarts, and the ranking snapshot.
Compare it across pages. If it changes, discard the accumulated pages. Then restart without `skip`.
A live offset identity requires an active watcher and a completed scan.

Incomplete fuzzy results withhold `next`. Retry without `skip` after the index is ready.

A completed resumed scan covers its suffix. Combine that result with the earlier legs.
A resumed scan cannot use `skip`. Increase `take` or narrow the scope if its page is full.

Read `scout://guide` through MCP `resources/list` and `resources/read` for the complete operating guide.
The resource remains available after `unload`.
Full mode preserves the original `success`, `data`, `meta`, and `error` envelope.
Failures retain that envelope in both modes. Compact status, diff, and feedback results retain their data fields.
The field paths in the reference sections below describe **full mode** unless specified otherwise.

## Fuzzy pagination

Fuzzy pagination uses a saved result set and returns `next.continuationToken` in compact mode.
Full mode returns the token in `data.continuationToken`.
Later pages retain the original results after file edits.
Pass the token with the same query, scope, and presentation options.
Do not combine it with `skip`.
You can change `take` and `responseDetail`.

A new query without the token creates a new ranking.
The cache retains at most 32 snapshots and 32 MiB of serialized results per process.
Snapshots expire two minutes after creation.
Expiry, eviction, and workspace reload require a restart without `continuationToken`.
A candidate cap or shared time budget can leave results outside the snapshot. The default fuzzy budget is three seconds; --find-budget overrides it.
Narrow the scope to find those results.

Snapshot pages need no watcher because they preserve their original matches.
Incomplete indexes and results above the cache limit have no continuation token.
The response includes recovery guidance in those cases.
Strict scan tokens retain their existing rules and are refused after index changes.

## Internals

- Product spec: [docs/specs/scout.md](docs/specs/scout.md)
- Architecture and tool contracts: [docs/specs/design/scout-architecture.md](docs/specs/design/scout-architecture.md)
- Decisions: [adr-005](docs/adr/adr-005-scout-stack.md), [adr-006](docs/adr/adr-006-scout-semantic-stack.md)
- Measurements: [docs/specs/design/semantic-performance.md](docs/specs/design/semantic-performance.md)

`server_status.siblings` reports whether glider (C#) or tglider (TS/JS) is installed on the machine, as a fact about the environment. Scout does not act on it: the MCP instructions carry no routing rule, and no result hint names another server. Deciding which server answers a query belongs to whoever configures the agent, not to scout's own prompt.

## Features

- Fuzzy (ranked, frecency-aware) and strict (`literal`/`regex`/`word`) search over file paths and content, for every language, from an index the file watcher keeps fresh. A strict search is exhaustive within its per-call time budget; past it, `meta.partial` and `data.coverage` report what was scanned.
- Structural search with ast-grep patterns (`fn $NAME($$$) -> Option<$T>`) and a declaration outline (`symbols`) for the nine linked grammars. Every other language answers lexically and says so in `meta.degraded`.
- Local semantic search: a natural-language question answered by fusing embedding search with a lexical ranking over the same chunks. Off by default; `--semantic` opts in.
- Honest results: a zero-hit strict search is an empty result, never a silent fuzzy fallback, and a truncated scan says it was truncated.
- Multiple roots without restarts: `load` adds, updates, or replaces roots. `unload` removes selected roots. `sync` synchronizes selected roots.
- Diff-to-declarations resolution for review via `changed_symbols`.
- Read-only by construction, offline at query time, and self-excluded from `git status`.

## What it searches

| `target` | Answers | Needs a grammar |
| --- | --- | --- |
| `files` / `content` | paths and text — fuzzy (ranked) or strict `literal`/`regex`/`word` (exhaustive within the time budget) | no |
| `structural` | ast-grep patterns: `fn $NAME($$$) -> Option<$T>` | yes |
| `symbols` | declaration outline, each match carrying `symbol{name, kind, container}` | yes |
| `semantic` | a natural-language question, over local embeddings | no |

Nine grammars are linked in; anything else answers lexically and says so in `meta.degraded`. Symbol kinds differ per language — only C# has `property`/`event`, only Rust has `trait`:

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
| markdown | `.md` `.markdown` | section |

The table is generated from `scout_structural::capabilities()`, which a test holds to what the parser actually emits — see `symbols.rs::documented_kinds_are_exactly_the_kinds_produced`. `server_status.tiers.structural.grammars` lists what the running build links.

## Tool Catalog (7)

- `find` - Primary search over the workspace. `target` selects `files`, `content`, `structural`, `symbols`, `semantic`, or `auto`; `auto` routes by query shape. `match` selects `fuzzy`, `literal`, `regex`, `word`, or `auto`; `auto` means fuzzy for files and literal for content. A strict match is exhaustive within the per-call time budget and reports `data.exhaustive: true`; past the budget it reports `meta.partial` instead. Fuzzy is ranked top-N and never exhaustive. `case` defaults to smart-case. `scope` takes `pathPrefix`, `globs` (`!` excludes), `languages`, and optional `rootIds`. Omission selects all loaded roots. `skip`/`take` page the result; `take` defaults to 50 and is clamped to the configured maximum (default 200). Every answer echoes the resolved `data.route` and the root it searched as `data.scope.root`.
- `server_status` - Index, watcher, and tier health; the resolved workspace `root`; on-disk store size; linked grammars; sibling servers; and license, telemetry, and feedback state. It answers while unloaded. It also answers while a stuck watcher apply blocks `find` and `sync`, so read `watcher.stalled` before treating a fast answer as a healthy one.
- `load` - Accepts either `root` or `roots`, plus `mode: "replace"` (default) or `"add"`. Each root object contains an absolute `root` and optional `semantic: true|false|null`. Replacement selects a new set. Addition updates named roots and retains unnamed roots. Scout validates all directories and configurations before it changes the set. A root outside the startup families requires `acknowledge: true` on each request. This acknowledgment does not expand those families.
- `unload` - Accepts optional `rootIds`. Omission removes all roots. An empty list, duplicate IDs, or unknown IDs rejects the request. Removed roots release their resources after admitted requests finish. Status and feedback remain available. Removal of an empty set is idempotent.
- `sync` - Accepts optional `rootIds` and `full`. Omission selects all roots. Plain synchronization applies pending changes. `full: true` rescans selected roots. Synchronization retains the loaded set and configuration snapshots. Reload named roots to reread their configurations.
- `changed_symbols` - Resolves a diff to the declarations it changed, for review. Each hunk carries both sides' full file text and a range on the side that changed. A declaration is `added` only when the other side's whole file lacks it, `removed` for the mirror, else `unknown`. Structural only: it emits no `symbolKey`, no body-only or signature-changed classification, and no blast radius.
- `send_feedback` - Disabled. Scout is frozen; the tool sends nothing and reports `no_endpoint`. It stays listed so that existing client configurations keep working.

One tool can reach the network: `load` with `semantic: true`, which may trigger the one-time embedding-model download. It is annotated `openWorldHint: true` so your client can prompt for it. `send_feedback` keeps the same annotation but sends nothing. Every other tool is annotated `false`.

## Preferred Tool Choices

- Start with `find` and leave `target: auto` unless you know the shape you want. A strict `match` routes `auto` to `content`, so query shape never overrules the mode you asked for.
- Use `match: literal`, `regex`, or `word` when the answer must be complete; the scan is exhaustive within its time budget and says so when it is not. Use `fuzzy` for an identifier or file hop where ranking beats completeness. `/re/` in the query forces regex and `"quoted"` forces literal without setting `match`.
- Use `target: symbols` to find a declaration by name, and `target: structural` to find code by shape. Write a structural pattern for the whole construct, modifiers included. In C#, a type pattern like `public class $C { $$$ }` matches, and so does a member pattern that opens with a modifier: `public void $NAME($$$) { $$$ }`, `private int $F;`, `public int $P { get; set; }`. `symbols` remains the simpler route to a member by name.
- Use `target: semantic` for a question stated in prose rather than identifiers. `data.route.tier` says `hybrid` when both the embedding and lexical legs agreed; a `score` above `0.0167` means both found it, and the score is never a similarity.
- Narrow with `scope` before raising `take`. A scoped exhaustive scan finishes inside its time budget; a repo-wide one may not.
- Check `data.scope.root` (or `server_status.root`) before reporting that something is absent. A search over the wrong root returns the same clean empty result as missing code.
- Prefer `load` over a restart when `server_status.root` is the wrong checkout — a git worktree, or a sibling repository. Scout does not repoint itself when the client's workspace roots change.

## Workflow Examples

- Locate a definition: `find { query: "ParseConfig", target: "symbols" }` -> read the file at the reported line
- Exhaustive rename audit: `find { query: "oldName", match: "word" }` -> page with `skip`/`take` -> follow a `continuationToken` if the scan stopped on budget
- Find code by shape: `find { query: "async fn $NAME($$$) -> Result<$T>", target: "structural", scope: { languages: ["rust"] } }`
- Answer a prose question: `find { query: "where are retries configured", target: "semantic" }` -> read `meta.semantic.state` and `etaSeconds` if it degraded to lexical
- Repoint a running server at a sibling worktree (`git worktree add ../feature`): `server_status` -> `load { root: "/path/to/feature", acknowledge: true }` -> continue searching. A worktree under the started root (`.claude/worktrees/feature`) needs no `acknowledge`.
- Review a diff: `changed_symbols` with each hunk's before/after text -> `find { query: "<declaration name>", target: "symbols" }` on each declaration it reports
- Reclaim memory before an idle stretch: `unload` -> later `load { root }`

```bash
# stdio, root resolved from where scout starts (see Claude Code Setup)
scout

# explicit root
scout --root /path/to/repo

# semantic tier on (one-time model download, then background embedding)
scout --semantic

# version
scout --version
```

Scout uses stdio; it has no HTTP transport. Use `scout --help` to list the CLI options.
`--no-semantic` remains accepted but is obsolete. `server_status` reports this obsolete option.

### Process lifetime

Use `scout --idle-timeout-secs 3600` to exit after one hour without client activity.
The default is `0`, which disables process idle shutdown. The option accepts nonnegative integer seconds.
The timer starts after the initial workspace load. It also covers clients that never send `initialize`.

Every MCP request and notification counts as activity, including pings and status calls.
An active request prevents idle shutdown. The full idle interval starts again when the last request finishes.
The option remains active after root changes and `unload`.

Semantic eviction is separate: `semantic.idle-evict-minutes` defaults to 30 minutes without a semantic query.
Lexical searches and pings can keep Scout alive while its unused semantic index leaves RAM.
Background work does not reset the process timer. Neither timer changes the other timer or its setting.
A process timeout shorter than the semantic timeout is valid; Scout exits before semantic eviction.
Shutdown signals the semantic worker to stop and uses the existing bounded cleanup path, including during eviction or re-warm.

Scout also exits when its direct parent process exits, independent of either timeout.
Unix checks the parent relationship; Windows retains a process handle and checks process creation times to reject reused PIDs.
If parent detection is unavailable, Scout reports the error on stderr; stdin closure and the configured idle timeout still apply.
Restart Scout after process shutdown. Semantic eviction alone keeps the connection open and restores the index on demand.

### Process limit overrides

CLI values override each workspace config and the defaults. They remain active after `load`, root changes, and `unload`.
Restart Scout to change or remove a CLI override.

| Option | Config key | Default without the option |
| --- | --- | --- |
| `--find-budget 500ms` | `limits.find-budget-ms` | 20000 ms for strict and structural scans; 3000 ms for fuzzy content |
| `--parse-cap 4000` | `limits.structural-parse-cap` | 2000 files |
| `--take-max 500` | `limits.take-max` | 200 results |
| `--load low` | `load` | `high` |

`--find-budget` accepts integer milliseconds, an `ms` suffix, or an `s` suffix. For example, `--find-budget 10s` sets ten seconds.
`--find-budget 0` disables search deadlines, including fuzzy content and strict resume verification.
Other caps, index readiness waits, and client timeouts remain active. Unlimited searches can exceed the client's timeout.
The config value `limits.find-budget-ms = 0` disables strict and structural deadlines. Fuzzy content keeps its separate default unless the CLI overrides it.
Both cap options require positive integers. `--load` accepts `low`, `medium`, `high`, or `full`.
Scout rejects duplicate limit options, missing values, and invalid values. There is no `--count-cap`; strict scans have no count cap.

## Installation

### Prerequisites

- npm channel: Node 18 or newer, for `npx` to fetch and run the wrapper. The wrapper spawns the platform binary; Node is not used at query time.
- Install script (Linux and macOS only): `curl`, `tar`, `awk`, and `sha256sum` or `shasum` for checksum verification, plus the POSIX basics it also calls (`uname`, `sed`, `head`, `mktemp`, `mkdir`, `mv`, `chmod`, `rm`). On Windows, use the npm channel.
- Homebrew channel: a working `brew`.
- Supported platforms: Linux x64 and arm64 (static musl, any distro), macOS Intel and Apple Silicon, Windows x64.

### Install

Any one of the three channels installs the same per-platform binary:

```sh
npx -y @glidermcp/scout@latest                       # npm (any machine with Node)
curl -fsSL https://raw.githubusercontent.com/glidermcp/scout/main/install.sh | sh     # no-Node machines (Linux/macOS)
brew install glidermcp/tap/scout                     # Homebrew (macOS/Linux)
```

`npx -y @glidermcp/scout@latest` needs no install step at all; MCP clients run it directly. The install script verifies the archive against the release's `SHA256SUMS`, places the binary in `~/.local/bin` (`SCOUT_INSTALL_DIR` overrides; it never uses sudo), and prints a `PATH` hint if that directory is not on it. `SCOUT_VERSION` pins a release instead of the latest. For a global npm install, `npm install -g @glidermcp/scout@latest` puts `scout` on `PATH` too.

### Update

```sh
npm install -g @glidermcp/scout@latest               # npm global install
curl -fsSL https://raw.githubusercontent.com/glidermcp/scout/main/install.sh | sh     # script: re-run it
brew upgrade scout                                   # Homebrew
```

An `npx ... @latest` config updates itself: `@latest` makes `npx` fetch the current release instead of reusing a copy already in the workspace.

### Install from Source

From a checkout of this repository:

```sh
cargo build --release
# binary: target/release/scout — point your MCP client at it, or copy it onto PATH
```

`node npm/pack-local.mjs` builds the host binary and packs a locally installable npm tarball set instead, if you want to exercise the wrapper.

### Uninstall

```sh
npm uninstall -g @glidermcp/scout                    # npm global install
rm ~/.local/bin/scout                                # script (or $SCOUT_INSTALL_DIR/scout)
brew uninstall scout                                 # Homebrew
```

Per-workspace state lives in `.glider/scout/` inside each repository; per-user state (models, embedding cache) lives in `~/.glidermcp`. Remove them if you want a clean slate.

## Claude Code Setup

```bash
# project scope — no --root: discovers the checkout that contains the launch directory
claude mcp add --transport stdio scout --scope project -- npx -y @glidermcp/scout@latest

# user scope
claude mcp add --transport stdio scout --scope user -- npx -y @glidermcp/scout@latest

# project scope with the semantic tier on at startup
claude mcp add --transport stdio scout --scope project -- npx -y @glidermcp/scout@latest --semantic
```

Replace `npx -y @glidermcp/scout@latest` with the binary path (`~/.local/bin/scout`, or the Homebrew `scout`) when you installed without npm.

### Workspace root and git worktrees

Scout resolves its workspace root in this order: the `--root` argument, else the git repository or worktree that contains the directory scout was launched in, else that directory itself. (The resolver has a slot for client-announced MCP roots, but scout does not feed it — see the architecture spec; `load` is the repoint primitive.)

Omit `--root` in the default per-worktree config. Scout automatically indexes the enclosing Git checkout of its launch directory, including from nested directories. No `load` or `unload` call is required. Project scope alone does not guarantee the launch directory; configure it when necessary. Keep `--root` for clients that start elsewhere, a smaller subtree, or a deliberately fixed checkout.

A parent-root search excludes linked worktrees under ignored paths. Complete initial misses retain an ignore-scope hint in both response formats. The returned root identifies the searched checkout. Use `load` only when an existing server must switch roots; no preceding `unload` is required. `unload` releases workspace resources without stopping the server. Unignored nested checkouts retain ordinary file membership.

Each root keeps its own lexical index under its own `.glider/scout/index/`; a new worktree builds that from scratch. The structural tier parses files from disk per query and has nothing to build. Semantic vectors are shared: the model lives once per user under `~/.glidermcp/models/`, and a content-addressed cache under `~/.glidermcp/embed-cache/` holds chunk vectors keyed by file content, so a worktree of an already-embedded checkout assembles its index in minutes rather than re-embedding.

The development build supports up to 16 roots in one process. Repeat `--root` to select startup roots:

```sh
scout --root /repo/app --root /repo/library
```

Each root reads its own `.glider/scout/config.toml`. Linked Git worktrees use their own directory and configuration.
Git does not copy ignored local configuration files into a new worktree. Copy the required configuration yourself.

Use `load` to manage the set without a restart:

```json
{"roots":[{"root":"/repo/app","semantic":true},{"root":"/repo/library","semantic":false}]}
{"mode":"add","roots":[{"root":"/repo/app","semantic":null}]}
```

Read root IDs from `server_status.roots`. Use `find.scope.rootIds`, `sync.rootIds`, or `unload.rootIds` to select roots.
Empty selectors, duplicate IDs, and unknown IDs reject the request. Omission selects all loaded roots.
A sibling worktree outside the startup families requires `acknowledge: true` each time you load it.

The deepest loaded root owns each file. Ancestor searches exclude loaded descendants, even when those descendants are not selected.
Each root applies its own ignore rules. Parent membership can expose descendant files after you remove the child root.
Scout does not promise physical deduplication of overlapping indexes.

One-root responses retain their existing root and path fields. Multi-root search returns `root: null`, a root table, and `rootId` on each match.
Paths remain relative to the root that owns each match. Counts, budgets, ranking, and pagination cover the selected union.
Coverage reports each selected root, including roots that the deadline prevented Scout from visiting.
Native symbol declarations precede fuzzy fallback candidates in a mixed response. Each lane reserves half the shared candidate horizon.
Native declarations use deterministic root, path, and source order. Fuzzy fallback candidates use one global ranking.

Status reports effective settings and semantic sources: `runtime`, `startup`, `root-config`, or `default`.
Load returns transition IDs for added, updated, unchanged, and removed roots. Unload returns removed IDs.
Effective no-op additions retain the generation and page identities. Other set changes invalidate pagination.
If a same-store reconfiguration fails after semantic work stops, retry the load to restore that tier.

CLI process overrides survive root changes. With one loaded root, its configuration controls process policy.
With several roots, the first startup root controls process policy. Each root retains its own semantic and ignore settings.
Worker allocation limits Scout-managed work. Search and embedding backends can use additional threads.

## Text Search Scope

Scout indexes the workspace honoring `.gitignore` and `.ignore`, like `rg`. Unlike `rg`'s default, it also indexes non-gitignored hidden files (`.github/`, `.vscode/`, `.env.example`) so they are searchable; `.git` and `.glider` stay excluded. Set `index-hidden = false` in `.glider/scout/config.toml` for exact `rg` scope.

Scout also honors the repository's `core.ignorecase`, which `rg` does not read. Git folds case on Windows and on a case-insensitive macOS volume. A `.gitignore` line reading `packages/` therefore excludes a `Packages/` directory, and scout excludes it too; without this rule it would index restored dependencies that `git check-ignore` reports as ignored. `server_status` reports the resolved value under `membership`. Set `gitignore-case-insensitive` in `.glider/scout/config.toml` to overrule the detection.

Exhaustive answers are bounded by a per-call time budget (`limits.find-budget-ms` in `.glider/scout/config.toml`). When a scan exceeds it, scout stops after a sorted prefix of the scope. The answer then reports `exhaustive: false`, `meta.partial: true`, and `data.coverage` with `scannedFiles`, `inScopeFiles`, and `stoppedAt`. A budget-stopped scan may also return a `continuationToken`. Pass it back with the same query and scope to resume where the scan stopped, and accumulate each leg's matches. The token is refused if the query, scope, or index changed.

Paths in every `find` result are workspace-relative with forward slashes (`pathStyle: absolute` to override), and previews are trimmed — never a whole file. Location fields depend on the target. `files` results carry the path only. `content`, `symbols`, and `structural` results carry a 1-based `line` and `column`; strict and syntax-aware matches add `endLine` and `endColumn`. `semantic` results are chunk-granular, so they carry `line` and `endLine` but no column.

## Semantic Search

The semantic tier is off by default. Enable it per root with `[semantic] enabled = true` in `.glider/scout/config.toml`.
Runtime load overrides take precedence over startup flags, root configuration, and the disabled default.
Omit `--semantic` when startup roots need different settings; that flag enables the tier for every startup root.
In add mode, omitted `semantic` retains an existing runtime override. `false` disables the tier. `null` clears the override.
Named loads reread configuration. Synchronization, including full synchronization, does not reread it.

Explicit semantic search ranks enabled roots semantically and reports disabled roots.
Whole-selection lexical fallback searches every selected root, including roots with semantic search disabled.
All eligible roots must be ready and use compatible models. Otherwise, the whole selection uses lexical fallback.
Automatic semantic routing requires every selected root to be enabled, ready, and compatible.
Scout ranks semantic results across the selected union. Compatible roots share a resident model and cached vectors.
Old semantic stores without a verified model identity rebuild once. Cached model files remain reusable without another download.

On the first start with the tier enabled, scout downloads one model (`snowflake-arctic-embed-xs`, about 86 MiB) into `~/.glidermcp/models/` and verifies every file against a checksum built into the binary. Every repository on the machine shares that download. That download is the tier's only network access, and no `find` call ever triggers it; set `model-path` to a directory you provisioned yourself to run fully offline.

`find` keeps working while the model downloads and the index builds. A `target: semantic` query answers lexically and sets `meta.degraded` until the tier is ready, carrying `meta.semantic { state, percentComplete, etaSeconds }` inline so you can tell a near-ready build from a long one. After `idle-evict-minutes` with no semantic query (default 30, `0` disables), scout evicts the resident index and model to free memory; the next query re-warms from disk without re-embedding or downloading.

`semantic.exclude` and `semantic.include` globs select what the tier embeds, on top of a built-in list that withholds lockfiles, vendored trees, minified bundles, generated sources, and committed package-manager payloads. `server_status.tiers.semantic` names the `costliestFiles` and counts `withdrawn` files by reason. On Apple Silicon, `device = "metal"` embeds on the GPU at a fraction of the CPU cost. See [Configuration](#configuration) for every key.

Scout includes changelogs in semantic search by default. A filename alone does not prove that a file is generated.
Use exact paths in `semantic.exclude` to omit known generated changelogs in your repository.
Text search still includes these files. A change to the configured filters changes the semantic store identity and requires an index rebuild.

## Configuration

Settings are optional and live in `.glider/scout/config.toml` under the workspace root. An unknown key is an error.

| Key | Default | Effect |
| --- | --- | --- |
| `ignore` | `[]` | Ignore globs on top of `.gitignore` and `.ignore`. |
| `frecency` | `true` | Ranks recently used files higher. Turn it off on network drives. |
| `index-hidden` | `true` | Indexes hidden files that git does not ignore. |
| `gitignore-case-insensitive` | from `core.ignorecase` | Overrides case folding in ignore rules. |
| `load` | `"high"` | CPU share: `low`, `medium`, `high`, or `full`. |
| `limits.take-max` | `200` | Largest page size. |
| `limits.preview-max` | `2000` | Largest preview, in characters. |
| `limits.fuzzy-pool` | `1000` | Fuzzy candidates kept before paging. |
| `limits.structural-parse-cap` | `2000` | Files that one structural query can parse. |
| `limits.find-budget-ms` | `20000` | Time budget of one exhaustive search. |
| `limits.sync-budget-ms` | `60000` | Time budget of one multi-root sync. `0` removes it. |
| `semantic.enabled` | `false` | Turns on semantic search. |
| `semantic.model` | `"snowflake-arctic-embed-xs"` | Embedding model. |
| `semantic.model-path` | shared cache | Model directory that you provide. |
| `semantic.device` | `"auto"` | `auto`, `cpu`, or `metal`. `auto` is the CPU. |
| `semantic.embedding-dims` | `384` | Vector length of the model. |
| `semantic.chunk-size` | `40` | Lines per chunk where no grammar covers the file. |
| `semantic.chunk-overlap` | `10` | Lines shared by neighboring chunks. |
| `semantic.top-k` | `20` | Default number of semantic results. |
| `semantic.exclude` | `[]` | Globs that are not embedded. |
| `semantic.include` | `[]` | Globs that are always embedded. Wins over `exclude`. |
| `semantic.embed-cache-cap-bytes` | `2147483648` | Size limit of the shared vector cache. `0` turns it off. |
| `semantic.idle-evict-minutes` | `30` | Idle time before the index leaves memory. `0` keeps it. |

## Basic Workflow

1. Call `server_status` to confirm the resolved `root`, that `indexedFiles` is populated, and which tiers are available.
2. Search with `find`. Start with `target: auto`; switch to a strict `match` when the answer must be complete, `symbols` or `structural` for syntax-aware questions, `semantic` for prose.
3. Read `data.route`, `data.scope.root`, and `meta.degraded` on every answer — they say which tier actually served it and over which root.
4. On an empty strict result, read the hint before concluding the code does not exist: check the root, the `word`/smart-case rules, and `meta.partial`.
5. To work in another checkout, call `load` with its absolute root. Call `unload` before a long idle stretch if memory matters.
6. Edits on disk reach the index through the watcher; `sync` is only for forcing it.

## Example Prompts

- `Find every place "RetryPolicy" is used as a whole word, and list the files.`
- `Show the declaration outline for anything named ParseConfig, C# only.`
- `Find all Rust functions that return Option<T> and take a &str.`
- `Where is request timeout handling configured? Use semantic search if it is ready.`
- `Check which root scout is indexing, and repoint it at the worktree I just created.`
- `Given this diff, which declarations changed?`

## Development

```sh
cargo build
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --check
```

Scout never mutates workspace source. Its only writes are `.glider/scout/` (workspace state), `~/.glidermcp` (shared models and embedding cache), and a one-time git exclude entry — see the architecture spec's invariant 1.

`SCOUT_BINARY_PATH` makes the npm wrapper spawn an explicit binary instead of resolving the platform package, for dev and test builds.

## Project Layout

- `crates/scout-core` — workspace root resolution, ignore rules, git self-exclusion, storage layout, watcher + freshness gate
- `crates/scout-lexical` — fff-backed lexical tier: fuzzy (ranked, frecency) and strict (exhaustive, disk-verified)
- `crates/scout-structural` — tree-sitter tier over the linked grammars (rust, typescript/tsx, javascript, python, go, java, csharp, ruby, markdown): ast-grep structural patterns (`target=structural`) and a declaration outline (`target=symbols`); parses from disk per query, never caches ASTs
- `crates/scout-retrieval` — shared retrieval spine (a lower layer, not a tier): pure-Rust candle embeddings + a flat int8 cosine vector index + a BM25 sparse index over the same chunk ids + the chunking seam (line-window fallback), reused by semantic search and (later) recall. CPU by default on all five targets; `darwin-arm64` also builds candle's Metal backend behind the `metal` feature, selected by `semantic.device` — slower, ~30× cheaper in CPU ([adr-006](docs/adr/adr-006-scout-semantic-stack.md))
- `crates/scout-semantic` — semantic tier: hybrid search (`target=semantic`) over the retrieval spine, fusing the two indexes by reciprocal rank and reporting `route.tier: hybrid` when both legs contributed; content-hash-keyed and watcher-fed into `.glider/scout/vectors/`; off by default (`--semantic` or `semantic.enabled = true` opts in), degrades to lexical until the model is ready. Provisioning lives in `scout-server` (`src/model.rs`): the model is downloaded once per user into `~/.glidermcp/models/` and verified against checksums baked into the binary, so a tier crate needs no network dependency
- `crates/scout-server` — MCP stdio host, tool schemas, router, telemetry/licensing, the feedback client (`src/feedback/`: the `send_feedback` tool's validator, scrubber and synchronous poster), the `changed_symbols` resolver (`src/changed_symbols.rs`), and the structural chunker (`src/chunker.rs`): it composes `scout-structural` declaration ranges with the retrieval spine's line-window primitives to embed whole functions/types where a grammar covers the file (a tier crate may not bridge the two, so this lives at the server layer)
- `npm/` — `@glidermcp/scout` wrapper + per-platform binary packages

## Distribution

The binary is the product; every channel is thin packaging over the same per-platform binaries (adr-005, esbuild/biome model):

```sh
npx -y @glidermcp/scout@latest                       # npm (any machine with Node)
curl -fsSL https://raw.githubusercontent.com/glidermcp/scout/main/install.sh | sh     # no-Node machines (Linux/macOS)
brew install glidermcp/tap/scout                     # Homebrew (macOS/Linux)
```

The no-Node channels download bare-binary archives from [github.com/glidermcp/scout](https://github.com/glidermcp/scout/releases) — byte-for-byte the binaries inside the npm platform packages, published with a `SHA256SUMS` manifest. The Homebrew formula lives in [glidermcp/homebrew-tap](https://github.com/glidermcp/homebrew-tap). The install script is [install.sh](install.sh).

npm packaging:

- `@glidermcp/scout` — the wrapper users install; `bin/scout.js` resolves the platform binary and spawns it (`SCOUT_BINARY_PATH` overrides resolution for dev/test).
- `@glidermcp/scout-{linux-x64,linux-arm64,darwin-x64,darwin-arm64,win32-x64}` — one package per platform (linux builds are static musl), listed by the wrapper as optionalDependencies **exact-pinned to the same version**. One release stamps a single version across the wrapper, the five platform packages, `Cargo.toml`/`Cargo.lock`, and `.mcp/server.json`, so mixed-version installs are unrepresentable.

Package sources live in `npm/`; binaries and LICENSE copies are dropped in at release time by `npm/assemble.mjs` and are gitignored. `node npm/pack-local.mjs` builds the host binary and packs a locally installable tarball set for development.

## Telemetry and Feedback

The last release sends nothing: it has no telemetry endpoint and no feedback endpoint. `send_feedback` stays in the tool list and reports `no_endpoint`. Searching is local. The only download is the optional semantic model, on a start with `--semantic` or a `load` with `semantic: true`.

Releases up to 4.3.1 send anonymous telemetry and can publish feedback. `--no-telemetry` or `DO_NOT_TRACK=1` disables both, and `GLIDER_FEEDBACK=0` disables feedback alone.

## Troubleshooting

- Strict search returns nothing but the code exists: read the hint. `match: "word"` searches `\bQUERY\b` and smart-case makes a capitalized query case-sensitive, so `Timeout` does not match `ConnectTimeout`. Retry with `match: "literal"` or `case: "insensitive"`. Then check `data.scope.root` — a search over the wrong root is the same clean empty result as missing code. Then check `meta.partial`.
- `exhaustive: false` with an INCOMPLETE SCAN hint: the scan hit its time budget or structural parse cap. Narrow the scope, or resume with the returned `continuationToken` when present. Restart Scout with a larger `--find-budget` for a budget stop or `--parse-cap` for a parse cap stop. Without a matching CLI override, increase `limits.find-budget-ms` or `limits.structural-parse-cap` in `.glider/scout/config.toml` and reload the workspace. Partial coverage cannot prove absence.
- `server_status.root` is the wrong checkout: your client started scout outside the repository, or you switched worktrees after it started. Call `load { "root": "<absolute path>" }`. A worktree under the started root needs nothing more; a sibling worktree or another repository needs `"acknowledge": true`. Pin `--root` in clients with only a global config.
- `target: semantic` answers lexically with `meta.degraded`: the tier is off (`--semantic` or `semantic.enabled = true` turns it on), the model is still downloading, or the index is still building. `meta.semantic.state` and `etaSeconds`, or `server_status.tiers.semantic`, tell "not ready yet" from "not enabled".
- `symbols` or `structural` degraded to lexical: no scoped file has a linked grammar, or the pattern compiled for none of the grammars present. `meta.degraded` names the uncovered languages; `server_status.tiers.structural.grammars` lists what this build parses.
- A structural pattern matches nothing: the pattern must describe the whole node, modifiers included. In C#, a member pattern needs its leading modifier (`public void $NAME($$$) { $$$ }`, not `void $NAME($$$) { $$$ }`). For a member by name, `target: symbols` is the simpler route.
- `find` and `sync` hang while `server_status` answers: a watcher apply is stuck. `server_status.watcher.stalled` and `stalledReason` say what is stuck. `server_status`, `load`, `unload`, `changed_symbols`, and `send_feedback` do not wait on the apply and keep answering. Restarting the server is the recovery.
- `scout: unknown argument`: use `scout --help` for the supported options. There is no HTTP transport. `--no-semantic` remains accepted but is obsolete.
- `scout` refuses to start with an expiry message: the binary predates the last release, which has no expiry. Update via the channel you installed with, or switch the config to `npx -y @glidermcp/scout@latest`.
- npm binary fails to resolve after install: the lockfile was generated on a different platform and omitted this platform's optional dependency. Remove `node_modules` and the lockfile, then reinstall. `SCOUT_BINARY_PATH` overrides resolution with an explicit binary.
- `scout: command not found` after the install script: add `~/.local/bin` (or `$SCOUT_INSTALL_DIR`) to `PATH`.
- Results include a directory git ignores on your platform: scout honors `core.ignorecase`; `server_status.membership` reports the resolved value, and `gitignore-case-insensitive` in `.glider/scout/config.toml` overrules it.

## License

MIT. See `LICENSE`.

## Live page validation

Strict, structural, and symbol page identities include fingerprints of the content each scan reads. A disk edit changes the identity before watcher delivery. Strict scan resumes also verify the earlier prefix. That verification has a separate time budget equal to limits.find-budget-ms. A changed prefix or an exhausted verification budget requires a restart.
