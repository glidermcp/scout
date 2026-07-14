# scout

Public release-asset home for **scout** — the universal, read-only code-intelligence MCP server (`@glidermcp/scout`).

This repository hosts the downloadable release archives only; scout's source lives in a separate repository. The binaries published here are byte-for-byte identical to those inside the npm platform packages, cut by the same release pipeline.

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
