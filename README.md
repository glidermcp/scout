# scout

Public release-asset home for **scout** — the universal, read-only code-intelligence MCP server (`@glidermcp/scout`).

This repository hosts the downloadable release archives only; scout's source lives in a separate repository. The binaries published here are byte-for-byte identical to those inside the npm platform packages, cut by the same release pipeline.

## What it does

Scout speaks MCP over stdio and exposes three tools:

- **`find`** — the front door: fuzzy (ranked, frecency) and exhaustive strict (literal/regex/word, grep semantics) search over files, paths, and content, with path/glob/language scoping and pagination, answered from a resident watcher-fresh index.
- **`server_status`** — index/watcher/tier health, detected sibling compiler servers (glider/tglider), store size, license and telemetry state.
- **`sync`** — flush pending watcher changes or force a full re-scan (rarely needed; queries self-flush).

If glider (C#) or tglider (TypeScript/JavaScript) is installed, prefer it for its language; scout covers every language as the universal fallback. Full tool documentation with parameters and examples: [npmjs.com/package/@glidermcp/scout](https://www.npmjs.com/package/@glidermcp/scout).

## Install

```sh
# npm (any machine with Node)
npx -y @glidermcp/scout

# no-Node machines (Linux/macOS)
curl -fsSL https://glidermcp.com/install.sh | sh

# Homebrew (macOS/Linux)
brew install glidermcp/tap/scout
```

## Releases

Each release is tagged `scout-vX.Y.Z` and carries:

- `scout-<platform>-vX.Y.Z.tar.gz` — bare native binary per platform (`linux-x64`, `linux-arm64`, `darwin-x64`, `darwin-arm64`; static musl on Linux)
- `scout-win32-x64-vX.Y.Z.zip` — Windows binary
- `SHA256SUMS` — checksums for every archive

The `curl | sh` installer and the [`glidermcp/homebrew-tap`](https://github.com/glidermcp/homebrew-tap) formula both resolve the latest release from here and verify against `SHA256SUMS`.

Documentation: <https://glidermcp.com>
