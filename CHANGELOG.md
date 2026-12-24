# Changelog

All notable changes to `scout` (`@glidermcp/scout`) are documented here.

## [4.4.0] - 2026-12-24

### Features

- remove the expiry date and telemetry, and switch to MIT

### Bug Fixes

- build the fff debouncer against notify 9.0.0
- update the cookie crate to 0.18.3

## [4.3.1] - 2026-10-31

### Bug Fixes

- invite feedback without the update and issue-search gate

## [4.3.0] - 2026-10-22

### Features

- add multi-root workspace search
- extend package validity to 90 days
- expose embedding reuse for Keep

### Bug Fixes

- preserve root search and semantic sync during reloads
- harden cancellation and revision reporting
- preserve lifecycle deadlines and response metadata
- adopt rmcp server config
- guide reproduction comments on existing issues
- avoid closed connections during model downloads
- update rustls to patched version
- keep commercial use free until Scout plans go on sale

## [4.2.0] - 2026-09-16

### Features

- support safe feedback retries

### Bug Fixes

- reject invalid and expired feedback retries

## [4.1.0] - 2026-09-13

### Features

- expose process-wide search limit overrides
- stop idle and orphaned server processes

### Bug Fixes

- correct reverted merge notes and public issue links
- retain process caps for unloaded inline tools
- explain ignored worktrees in empty searches
- check issues and updates before feedback
- keep feedback handshake within its size budget
- clarify safe feedback prerequisites
- separate feedback prerequisite steps
- restore feedback triggers and product checks

## [4.0.0] - 2026-09-08

### Breaking Changes

- return compact results and expose the guide on demand

### Features

- emit feedback_submitted telemetry carrying the reportId
- preserve fuzzy rankings across snapshot pages

### Bug Fixes

- correct stale C# member-pattern claim in find description
- retain coverage for an empty compact scope
- retain index identity across compact offset pages
- track content edits in compact page identity
- bind offset pages to semantic ranking state
- preserve recovery for incomplete ranked searches
- assign snapshot creation time under the cache lock
- validate page content and bound fuzzy scans
- encode SHA-256 digests after sha2 update

### Code Refactoring

- extract model download into a scout-provision crate

## [3.5.0] - 2026-09-03

### Features

- diff→declarations core for the changed_symbols review primitive
- the changed_symbols review-primitive tool (FR1)

### Bug Fixes

- remove the model staging dir when creating the destination fails
- resolve changed_symbols per line and classify across both diff sides
- pair changed_symbols by touch state so overloads and renames classify right
- scale changed_symbols to large diffs and harden its inputs
- report ambiguous same-name declarations as unknown, and cut per-hunk rework
- pair overloaded declarations across a pure rename
- report changed_symbols spans as 1-based lines, tighten pure rename and paths
- use the shared review-primitives range shape and bound the parse

### Code Refactoring

- read the range-past-file error more plainly

## [3.4.0] - 2026-09-02

### Features

- content-addressed embedding cache so semantic re-load is cheap
- content-addressed embedding cache for cheap semantic re-loads
- bring the semantic tier up on load, safely
- inline semantic build ETA and state in find
- evict the resident semantic index after idle, re-warm on demand

### Bug Fixes

- tighten the embedding-cache key, eviction, and telemetry after review
- harden the embedding cache after the second review
- quiesce every vectors-store writer before a reload reopens it
- keep the inline semantic state consistent and race-free
- re-warm an idle tier on the default NL path, serve nothing stale
- make idle eviction race-safe with concurrent semantic queries
- close the remaining eviction/flusher and re-warm races

## [3.3.0] - 2026-09-01

### Features

- runtime load/unload to repoint the index at a worktree

### Bug Fixes

- report the root a find actually searched
- hold the root copy to the sentence limits
- free the initial index on unload and harden the lifecycle gate
- tighten the load/unload lifecycle after review
- quiesce the outgoing warmer only on a same-root reload
- scope runtime load to lexical+structural and make generation atomic

## [3.2.0] - 2026-08-29

### Features

- report gaps to the developers with send_feedback
- raise the default find budget from 8s to 120s

### Bug Fixes

- use as_chunks for the UTF-16 pair split
- move ast-grep-core with ast-grep-language
- return the rmcp 3 CallToolResponse from call_tool
- stop trusting an unproven answer, and repair an invalid install id
- promise refusal for the file names the rule actually lists
- keep an unconfirmed delivery uncertain, and stop touching shared state when off
- keep a malformed report id out of the caller's answer
- bound the raised find budget by the client deadline

## [3.1.0] - 2026-08-23

### Features

- stop recommending other servers

## [3.0.0] - 2026-08-23

### Breaking Changes

- count every match instead of stopping at 10,000
- count matches without building the ones it discards
- drop the guidance for a stop that no longer exists

## [2.1.0] - 2026-08-22

### Features

- report which find route answered a query
- tell an existing install that the route fields are new
- report the running build in server_status

### Bug Fixes

- make the structural no-match hint recommend a pattern that matches
- search UTF-16 files instead of skipping them silently
- report a query marker as the requested match, not auto
- let skip page past the strict count cap
- apply the paging rule to the structural and symbol tiers
- give the structural walks a clock of their own
- bound the structural walk by nodes, not by matches
- match C# members with a structural pattern
- settle a structural pattern once per grammar, not per file

### Performance Improvements

- stop re-reading files that hold no match

## [2.0.0] - 2026-08-20

### Breaking Changes

- turn the semantic tier off by default; add --semantic to opt in

### Features

- allow free personal, open-source, and evaluation use in a new EULA
- resolve the workspace root to the enclosing git worktree

### Bug Fixes

- only call --no-semantic obsolete when dropping it changes nothing
- stop advising a flag pair that refuses to start

## [1.2.1] - 2026-08-14

### Bug Fixes

- honor an explicit literal, regex, or word search when the target is not named

## [1.2.0] - 2026-08-14

### Features

- withdraw committed package-manager payloads from the semantic tier
- cover NuGet's PackageReference layout and Yarn 1 PnP
- parse NuGet versions as SemVer and prune before publishing
- sweep withdrawn paths in one pass and catch .dist-info

### Bug Fixes

- honor core.ignorecase when matching gitignore rules
- correct three gaps in core.ignorecase detection
- rank the git exclude file below a per-directory gitignore
- contain a chunker panic on the sequential planning path too
- reject a find enum value the server does not implement
- bound the parse itself, not just the file loop
- stop counting a file the scan abandoned as scanned
- keep the chunker's boundaries out of this change

## [1.1.0] - 2026-08-07

### Features

- report whether the index is advancing in server_status
- resume a budget-stopped scan with a continuation token

### Bug Fixes

- never index GliderTrace's state directory
- rank the subsystem an acronym names above an incidental match
- recognise all-caps acronyms and stop boosting word queries
- match acronym runs at every occurrence and page deep enough to rank them
- do not rank an acronym that is only the front of a longer word
- keep the initials of an acronym that runs into a CamelCase word
- keep a semantic apply a caller waits on out of the background share
- pass the work kind through every caller-wait path and reserve enough to matter
- size reconcile batches from the share the work kind can get
- report the background build's real worker limit, and expose the reserve
- detect an npx- or npm-installed tglider, not only one on PATH
- probe local npm installs and stop mutating env in tests
- make sibling detection a function of its input, not of the host PATH
- resolve npm config from npmrc, and walk up for a hoisted install
- resolve npm config the way npm does, and reject an expired cache entry
- issue continuation tokens only where a resume is exact
- withhold continuation tokens a resume cannot honour
- bind continuation tokens to the server run that issued them
- stop the watcher treating a file it read as a file that changed
- withhold continuation tokens in four more cases a resume cannot honour
- invalidate a continuation token on a queued watcher event too

### Performance Improvements

- reserve workers for queries so the embedding build cannot starve them

## [1.0.0] - 2026-08-04

### Breaking Changes

- stop telling users tglider needs scout on PATH
- route TS/JS text search to scout, not to tglider

### Features

- hybrid retrieval — fuse a lexical ranking into the semantic tier
- fuse a lexical ranking into the semantic tier
- report the hybrid route, and say what score now means

### Bug Fixes

- make the harness fuse as production does, and stop three leaks
- finish three fixes I had only half made, and re-measure
- drop the lexical index on either save failure, and fold unicode
- re-arm the flush when a stale lexical index cannot be removed
- withhold the lexical leg until it covers the workspace, and bound a query
- never persist a half-built lexical index, and bump the tokenizer
- open the lexical leg on coverage, not on a completed reconcile

## [0.9.0] - 2026-08-03

### Features

- opt-in Apple Metal backend for the semantic tier
- add an opt-in Apple Metal backend for the semantic tier

### Bug Fixes

- compare rg parity on the same scope
- make the Metal guards actually guard, and retry the CPU
- stop the build harness from measuring the wrong thing

## [0.8.0] - 2026-07-31

### Features

- cut markdown at its headings and stop one file taking a whole result
- make the semantic tier diagnosable and fixable from inside a repository
- let a repository correct which files the semantic tier embeds
- make server_status explain what the semantic build did
- report a completed index build to telemetry, in buckets

### Bug Fixes

- stop the semantic tier costing more than it returns, and scan in parallel
- stop the semantic tier costing more than it returns
- address the Codex review on the tier-cost and parallel-scan work
- satisfy clippy's unnecessary_sort_by on the nested-ignore ordering
- address the Codex review on the parallel embedding build
- stop reading a file the chunker was always going to reject
- close the three Codex findings on the markdown slice
- close the second Codex round on the markdown slice
- give a markdown heading the heading above it as its container
- withdraw the .NET SDK's generated dependency manifests
- report the build that happened, not the one the store implies
- name the build cold only when it started from nothing

### Performance Improvements

- scan the workspace in parallel, keeping the sorted-prefix contract
- plan the embedding build in parallel, with a configurable load level
- draw the largest file first so a batch does not end on one worker

## [0.7.0] - 2026-07-27

### Features

- declare grammars and symbol kinds in one tested place
- turn the semantic tier on by default
- turn the semantic tier on by default, add --no-semantic

### Bug Fixes

- stop telling the model unsearched files were searched
- stop structural claiming coverage of files it never opened
- make the coverage disclosure name what it actually covered
- close the last two ways a structural answer overstated coverage
- stop promising an offline process that telemetry still contacts
- make a default-on tier safe to shut down and to fail

## [0.6.0] - 2026-07-25

### Features

- outline c# properties, events and the rest of a type's surface

### Code Refactoring

- share the c# lambda kinds and name the sole-declarator guard

## [0.5.0] - 2026-07-24

### Features

- chunk semantic embeddings at declaration boundaries (B4.4)
- outline js/ts function bindings, not just declarations

### Bug Fixes

- disclose budget-truncated scans and speed the exhaustive tier up
- keep the sibling hint on a truncated scan
- name the limit that stopped a scan, and count the caller's scope
- attach doc comments, open namespaces, gate semantic on a warm index
- certify a warm store on disk and chunk JS arrow consts
- bump the chunker scheme and name private-field objects

## [0.4.0] - 2026-07-23

### Features

- B4.1 retrieval spine (scout-retrieval)
- reserve the semantic vectors path and [semantic] config
- add the scout-retrieval spine (embedder, vector index, chunker)
- semantic tier behind find target=semantic (B4.2)
- provision the embedding model automatically (B4.3)

### Bug Fixes

- stamp scout-retrieval in Cargo.lock on release
- harden the retrieval spine after review
- reject non-UTF-8 chunks and validate the vector store on open
- harden the semantic tier after review
- harden model provisioning after review

## [0.3.0] - 2026-07-22

### Features

- B3 structural tier — ast-grep patterns behind find
- add scout-structural crate with the ast-grep engine and grammars
- answer find target=structural from the structural backend
- report the structural tier in server_status and the find surface
- tree-sitter symbol outline for find target=symbols (B3.1)
- extract a tree-sitter symbol outline in scout-structural
- answer find target=symbols from the tree-sitter outline
- B3.2 more languages — javascript, python, go, java, ruby
- link javascript, python, go, java, and ruby grammars and outlines

### Bug Fixes

- mask every metavariable form before deriving the prefilter token
- stamp scout-structural in Cargo.lock on release
- report partial when a structural scan overruns its deadline
- extract signature items, abstract methods, and record structs
- address Codex review of the structural and symbol tiers
- extract function-valued const/let bindings in the symbol outline
- refine symbol extraction for method/interface/annotation edge cases

### Code Refactoring

- share the scan guards and preview windowing across tiers
- centralize the ERROR-node pattern rejection in one helper

## [0.2.0] - 2026-07-17

### Features

- index non-gitignored hidden files by default
- run index flush on a background thread

### Bug Fixes

- incremental-apply correctness fixes and cleanup
- rewalk membership on file→symlink and file→dir transitions
- forward ignore-file events to the engine when hidden indexing is off
- run the full-sync rebuild under the gate's apply lock
- forward ignore-file events even when the rules match the file itself

### Performance Improvements

- incremental indexing hardening (scoped re-walk, background flush, hidden files)
- apply index changes by scoped re-walk instead of full workspace walk

### Code Refactoring

- apply returns Result for re-queue-vs-drop policy
- drop the unused apply-error taxonomy and minimal-roots step

## [0.1.0] - 2026-07-15

### Features

- scaffold Rust workspace with scout-core and CI
- lexical engine, MCP server, telemetry client, and e2e suite
- finish B1 distribution — npm packages, release planner, multi-platform release workflow
- add npm distribution packages and platform shim
- B1.1 no-Node distribution — public release archives, curl|sh installer, Homebrew tap

### Bug Fixes

- address self-review findings in scout-core
- address Codex review of the lexical/server slice
- propagate child signal deaths and refuse unsafe publish retries
