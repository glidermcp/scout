# ADR-005: Scout Stack, Distribution, and Scope

> Historical document from the time of development. Scout is frozen. Some documents and products that this text names are not part of this repository.

## Status

Accepted. The text-search federation clause under Consequences — "one search implementation for the portfolio; `glider`/`tglider` delegate text-search to `scout`" — is superseded by adr-007, which returns text search to each server's own loaded workspace, and — for `tglider` only — by adr-008, which removes its `search_text` rather than reimplement it. So `glider` searches its loaded documents and `tglider` has no text search at all; neither calls `scout`. The **project-memory (`remember`/`recall`) clause** — that `scout` carries agent knowledge on its shared retrieval spine — is also superseded (2026-09-04): that capability moved to a standalone product, `keep`, because a durable knowledge *write* crosses `scout`'s read-only mandate; `keep` reuses `scout-retrieval` and the shared model download but is its own server. Everything else here stands, including the name, Rust, the distribution model, the read-only mandate, and the universal-baseline-with-compiler-grade-upgrade routing rule.

## Context

`scout` (`@glidermcp/scout`) is a new portfolio product: a universal, read-only code-intelligence MCP that works on any repository and language, federates with the compiler-grade servers (`glider`, `tglider`) rather than replacing them, and carries project memory (`remember`/`recall`) on a shared local retrieval engine. Full product detail: [scout spec](../specs/scout.md). Sliced plan: scout-roadmap.md.

Unlike `glider`/`tglider` (a `.NET` and a Node product, each tied to its language's compiler), `scout` is language-agnostic and must run anywhere — including repos whose teams have neither `.NET` nor Node. That makes distribution, not just implementation language, the defining constraint. This ADR fixes the B0 decisions that gate implementation.

## Decision

**Name and identity.** The product is `scout`, published as the scoped npm package `@glidermcp/scout`, command `scout`. The scope sidesteps the exhausted single-word npm namespace and ties the product to the public brand. The word "memory" is never used on `scout`'s surface, to stay distinct from the unrelated `glider-memory` heap profiler; the knowledge feature is `remember`/`recall`.

**Implementation language: Rust.** The new tiers (lexical, structural, semantic, LSP orchestration) are built in Rust. Native-binary distribution is Rust's default, the lexical layer can integrate [`fff`](https://github.com/dmtrKovalenko/fff), and the tree-sitter / vector ecosystem is native there. `glider` and `tglider` stay in `.NET`/TS; only this new server is Rust.

**Distribution: runtime-free native binary, npm-first.** `scout` ships as a self-contained per-platform binary. The binary is the product; package managers are thin wrappers that fetch the right prebuilt binary (the esbuild/swc/biome model). Channels:

- **v1: npm only**, as `@glidermcp/scout` — where MCP clients already live (`npx`).
- **Fast-follow: Homebrew and a `curl | sh` install script** — to cover the no-Node audience (`.NET`-only, Go, Rust, Python shops) with the same published binary.
- **Deferred/on-demand:** cargo (needs the Rust toolchain — wrong audience), nuget/`dotnet tool`, scoop/winget.

No managed runtime is ever required of the user.

**Scope: read-only, universal baseline with compiler-grade upgrade.** `scout` never mutates code — editing stays in `glider`/`tglider`, which alone have the compiler-grade safety machinery. `scout` covers all languages including C#/TS, but the routing rule is *prefer `glider`/`tglider` for their language when installed, else `scout`*, and `scout` skips standing up a language's LSP backend when a sibling compiler server already owns it. Precise navigation (the LSP tier) is in scope but is the last slice (B6) because orchestrating external language servers is the heaviest operational work.

## Consequences

Positive:

- a TS-only shop, a `.NET`-only shop, or any polyglot/other-language shop can all run `scout` with no extra runtime install
- one search implementation for the portfolio; `glider`/`tglider` delegate text-search to `scout` instead of each maintaining their own
- the universal baseline removes the coverage cliff for languages outside `.NET`/TS while leaving the compiler-grade precision intact
- semantic search and project memory share one local retrieval engine, making the suite cohere rather than ship three unrelated tools

Tradeoffs:

- Rust is a third toolchain for the team (new CI, cross-platform binary builds, release plumbing) — hidden from users but real for maintainers
- the LSP tier depends on external language servers being present (or later bundled), so precise navigation degrades to retrieval when a server is missing
- two products in the portfolio touch "memory" conceptually (`glider-memory` heap analysis vs `scout`'s `remember`/`recall`); mitigated by keeping "memory" off `scout`'s surface

## Rejected Alternatives

- **`.NET` with NativeAOT**: would reuse team familiarity, but the Rust lexical/tree-sitter/vector ecosystem is stronger. Kept as the fallback if Rust adoption proves too costly.
- **Requiring a managed runtime (Node or `.NET`)**: rejected — it reintroduces exactly the cross-ecosystem install barrier the product exists to avoid.
- **Bare unscoped npm name**: rejected — the single-word namespace is exhausted; scoping under `@glidermcp` is cleaner than a coined or compromised name.
- **Replacing the compiler servers' search outright**: rejected — lexical/disk-ground-truth search and compiler-grade precision are complementary; `scout` federates with `glider`/`tglider`, it does not supersede them.
- **Allowing `scout` to edit code**: rejected — safe semantic edits need compiler-grade correctness that a generic-LSP/retrieval backend cannot guarantee.
