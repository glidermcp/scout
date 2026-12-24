# Scout

> **Scout is frozen.** Development stopped in December 2026. There are no further releases, fixes, or support.
> The last version keeps working: it has no expiry date, sends no telemetry, and is under the MIT license.
> The source is at [github.com/glidermcp/scout](https://github.com/glidermcp/scout).

Scout gives your coding agent local repository search across languages, through MCP.
Find text, files, declarations, and code patterns, with optional semantic search for concepts.

## Install and connect

Install Node.js 18 or later and check the package:

```sh
npx -y @glidermcp/scout@latest --version
```

Add `npx -y @glidermcp/scout@latest` to your MCP client as a stdio server.
Scout searches the checkout that contains its launch directory. Pass `--root <path>` when the client starts elsewhere.
Keep npm optional dependencies enabled so the wrapper can select your platform binary.
Supported platforms are Linux x64/arm64, macOS Intel/Apple Silicon, and Windows x64.

Versions up to 4.3.1 have an expiry date and stop starting after it. Update to the last version, which has none.

## Scope

Scout honors ignore rules. An incomplete search cannot establish that code is absent.
Semantic search is optional; its first use can download a model and build a local index.
See the [full reference](https://github.com/glidermcp/scout#readme) for tools, options, and troubleshooting.

## Privacy

Scout leaves source files unchanged. It stores its index under `.glider/scout/` and shared state under `~/.glidermcp/`.
It adds a Git exclude entry for workspace state. Search stays local, and the last version sends no telemetry or feedback.
Your MCP client controls which returned content reaches its model provider.

MIT license.
