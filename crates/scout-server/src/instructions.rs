//! A short handshake and an on-demand operating guide.
//! Grammar names and symbol kinds come from the linked parsers.

use std::sync::LazyLock;

/// Short because some clients prepend these instructions to every tool.
pub const SERVER_INSTRUCTIONS: &str = "Scout indexes its startup roots. Check root or roots in each response. Use load to change the active roots. \
Source files stay unchanged. Responses default to compact; responseDetail: full returns the original envelope and diagnostics. \
\n\nFor find, complete means exhaustive scan coverage, not the last page. reason: ranked means a ranked result, not an interrupted scan. \
Ignore rules can exclude other nested worktrees. Partial coverage and degraded results cannot prove absence. Apply next to the same query and scope. Replace skip with continuationToken or vice versa. \
\n\nA completed resumed scan covers its suffix. Combine it with earlier legs. Offset pages include pageIdentity. Restart without skip if it changes between pages. Fuzzy tokens preserve a saved ranking for two minutes. \
\n\nRead scout://guide for routes, grammars, limits, and recovery. load with semantic: true can download a model. \
Scout is frozen: it gets no fixes, and send_feedback sends nothing.";

/// The full guide, with the linked grammars and their symbol kinds filled in.
pub static OPERATING_GUIDE: LazyLock<String> = LazyLock::new(|| {
    let guide = INSTRUCTIONS_TEMPLATE
        .replace(
            "{grammars}",
            &scout_structural::supported_grammars().join(", "),
        )
        .replace("{kinds-by-grammar}", &kinds_by_grammar());
    format!(
        "{SERVER_INSTRUCTIONS}\n\nResponse formats\n\nAll tools accept responseDetail: compact (default) or full. Full retains the success/data/meta/error envelope. Failures retain that envelope in both modes. \n\nCompact find returns root, complete, and matches. Empty scopes retain zero coverage counts. It omits request echoes and timing. A match uses text for its preview. Full retains language, highlight spans, and single-line end positions. Compact retains declaration and multiline extents. \n\nAn omitted column means column 1. Automatic or changed routes remain explicit. next supplies replacement arguments for the same query. A resumed scan cannot use skip. Increase take or narrow the scope when its page is full. \n\nreason: ranked means non-exhaustive ranking; scan_limit means a scan stopped. partial_scope means lost coverage; unavailable means the requested route produced no usable search. A continuation token resumes a scan or a fuzzy snapshot. Status, diff, and feedback results retain their data fields without the outer envelope. Populated degradation and semantic state remain visible.\n\nFull response reference\n\nOffset pages retain an opaque pageIdentity through the last page. It includes file edits, workspace loads, server restarts, and the ranking snapshot. Compare it across pages. If it changes, discard the accumulated pages. Then restart without skip. A single-root live offset identity requires an active watcher and a completed scan. Multi-root identities use owned-file fingerprints. Strict, structural, and symbol page identities include fingerprints of the content each scan reads. A disk edit changes the identity before watcher delivery. Strict scan resumes also verify the earlier prefix. Single-root verification has a separate time budget equal to limits.find-budget-ms. Multi-root verification shares the operation deadline. A changed prefix or an exhausted verification budget requires a restart.\n\nIncomplete fuzzy results withhold next. Retry without skip after the index is ready. A failed semantic query reports unavailable with recovery guidance.\n\nFuzzy pagination uses a saved result set. Later pages retain the original results after file edits. Pass the returned continuationToken with the same query, scope, and presentation options. Do not combine it with skip. You can change take and responseDetail. A new query without the token creates a new ranking.\n\nMixed symbol routes use a saved merged result set. Native declarations precede globally ranked fuzzy fallback candidates. Each route receives half the global candidate horizon. Native order uses root, path, and source position. Fuzzy scores rank only the fallback candidates.\n\nThe cache retains at most 32 snapshots and 32 MiB of serialized results. Snapshots expire two minutes after creation. Expiry, eviction, and workspace reload require a restart without continuationToken. A candidate cap or shared time budget can leave results outside the snapshot. The default fuzzy budget is three seconds; --find-budget overrides it. Narrow the scope to find those results.\n\nThe field paths below describe responseDetail: full.\n\n{guide}"
    )
});

/// `rust: enum/function/…; typescript: …` — so the model knows up front that a
/// `property` exists only in C# and a `trait` only in Rust, instead of searching
/// for a kind the language cannot produce.
fn kinds_by_grammar() -> String {
    scout_structural::capabilities()
        .iter()
        .map(|c| format!("{}: {}", c.grammar, c.kinds.join("/")))
        .collect::<Vec<_>>()
        .join("; ")
}

const INSTRUCTIONS_TEMPLATE: &str = "\
scout is the universal, read-only code-intelligence server: lexical search over any \
repository and any language from a resident, watcher-fresh index, plus syntax-aware \
search — structural patterns and a symbol outline — where a grammar ships.

Usage:
Process lifetime: --idle-timeout-secs sets an optional client inactivity timeout in seconds. The default 0 disables it. \
MCP requests and notifications reset it; active requests prevent idle shutdown. Root changes and unload retain the setting. \
The semantic eviction timer remains separate: semantic.idle-evict-minutes defaults to 30 minutes without semantic queries. \
Background work does not reset process activity. Parent exit also stops Scout. Restart Scout after process shutdown.

- `find` is the primary front door. Strict modes (match: literal|regex|word) are \
exhaustive over the workspace (grep semantics, `exhaustive: true`); fuzzy is ranked \
top-N with frecency and never exhaustive. `target: auto` routes by query shape; every \
response echoes the resolved route in data.route. A strict match routes `auto` to \
`content`, so query shape never overrules it. An explicit target keeps its route, and \
meta.degraded then names the match it did not use.
- A zero-hit strict search returns an honest empty result (success: true, no matches); \
retry hints may suggest a fuzzy retry, but scout never silently falls back. `match: \"word\"` \
searches \\bQUERY\\b and smart-case makes a capitalized query case-sensitive, so it will not \
match a longer identifier the query is only part of — read a hint before concluding the code \
does not exist.
- One Scout instance supports up to 16 roots. Repeat --root for startup roots. Each root reads its own .glider/scout/config.toml.
Single-root answers retain root and relative paths. Multi-root answers return root: null, a roots table, and rootId on each match.
Use scope.rootIds to select one or several loaded roots. Unknown, duplicate, or empty selectors fail before the operation.
The deepest loaded root owns each file, including when the selector excludes that root. Physical indexes retain their own membership.
Check server_status.roots for the root IDs, effective settings, semantic state, and watcher health.
- Complete initial misses in both response formats explain ignored files, including linked worktrees under ignored paths. \
The hint suggests load only when another checkout was intended. Normal startup needs neither load nor unload.
- Exhaustive answers are bounded by a per-call time budget. When a scan exceeds it (or the \
structural parse cap) it stops after a *sorted prefix* of the scope and everything after that point \
is unsearched: `exhaustive: false`, `meta.partial: true`, and `data.coverage` reports \
scannedFiles/inScopeFiles/stoppedAt with a leading INCOMPLETE SCAN hint. Never read a truncated \
scan as \"no such code\" — narrow with scope.pathPrefix/globs/languages, or raise \
limits.find-budget-ms in .glider/scout/config.toml if no CLI override is set. Restart Scout with --find-budget to override the budget; 0 disables the deadline.
- Process options override every loaded workspace config. Use --parse-cap for limits.structural-parse-cap and --take-max for limits.take-max. \
Use --load low|medium|high|full for Scout-managed workers. Overrides survive root changes and unload. Restart Scout to change them. Search and CPU embedding backends can use additional system-derived threads. The Scout worker setting does not bound those backend threads. server_status.resourceLimits reports this limitation. \
--find-budget also overrides the separate fuzzy content budget. Candidate caps and client timeouts still apply with --find-budget 0.
- A scan stopped by its *budget* can also return a `continuationToken`. Pass it back with the \
same query and scope. The resumed scan starts where the previous one stopped. Repeat until a \
leg reports `exhaustive: true`. Each leg returns its own matches and its own coverage counts, \
so accumulate them. The token is refused if the query, the scope, the earlier file content, or the index changed, \
because resuming then could skip or repeat files. Only the exhaustive text tiers issue one, \
and a leg that returned fewer matches than it found does not: raise `take` first.
- `target: structural` matches ast-grep patterns — `$NAME` for one node, `$$$` for many \
(e.g. `fn $NAME($$$) -> Result<$T>`) — for {grammars} (.tsx and .jsx included); check \
server_status.tiers.structural.grammars.
- Structural pattern syntax: the parser reads each pattern on its own, and the pattern \
matches the whole shape of a node. Write the pattern for the construct itself. Include the modifiers. In C#, \
a type pattern like `public class $C { $$$ }` matches, and so does a member pattern that opens \
with a modifier, like `public void $NAME($$$) { $$$ }`. `target: symbols` finds a member by name.
- Structural coverage: scoped files whose language has no grammar are not searched. The \
answer stands for the rest but is reported exhaustive: false, meta.degraded names the \
uncovered languages, and data.coverage compares scannedFiles with inScopeFiles. The query \
degrades to a literal search in two cases. No scoped file has a grammar, or the pattern \
compiles for none of the grammars present. meta.degraded says which.
- `target: symbols` returns a tree-sitter declaration outline — each match carries \
symbol{name, kind, container}, read from the parse tree (no compiler) — for the same \
grammars; scoped files without one are not parsed, and meta.degraded names those \
languages. Only when no scoped file has a grammar does it fall back to a lexical fuzzy \
identifier search. Which kinds a language can produce differs — {kinds-by-grammar}.
- `target: semantic` answers a natural-language question by fusing embedding search with a \
lexical ranking over the same chunks (ranked, never exhaustive). route.tier reports hybrid when \
both contributed and semantic when only the embeddings did. score is 1/(60+rank) summed over the \
legs that ranked a chunk, so it is bounded at 0.0333 and means the same in every query. Above \
0.0167 both legs found the result; below it, either leg count is possible, because two legs \
ranking a chunk near position 100 also sum below that. It is not a similarity and says nothing \
about how close the text is. It is off by default, because enabling it embeds the whole \
workspace in the background and that cost scales with the tree. Pass --semantic, or set \
semantic.enabled = true in .glider/scout/config.toml, to enable it. Scout then downloads the \
embedding model once per user, into ~/.glidermcp/models/. That download runs on a start with \
semantic enabled, or when a load{semantic:true} enables the tier for a root. With semantic off, \
scout downloads nothing and the process is fully offline. \
Semantic queries degrade to a lexical fuzzy search until the tier reports available in \
server_status.tiers.semantic. They say so in meta.degraded, and that tier reports why it is \
not ready yet. A requested-semantic find also carries meta.semantic inline: state always, plus \
percentComplete and etaSeconds while the index is building. Read etaSeconds to tell a near-ready \
build from a long one, with no server_status call. After semantic.idle-evict-minutes with no \
semantic query (default 30, 0 disables), scout evicts the resident index to free memory. The next \
semantic query re-warms it from the disk store, embed-free and without any download. auto routes a \
natural-language query here when the tier is available.
- Verified model identity includes weights, tokenizer, configuration, and embedding options. Older semantic stores rebuild once; model files remain reusable.
- semantic.exclude and semantic.include in .glider/scout/config.toml select which files the \
semantic tier embeds. An include glob wins over an exclude glob. Both win over the built-in \
low-signal list. Use them when server_status.tiers.semantic names a costly file in \
costliestFiles, or when a generated tree crowds out the results. SCOUT_SEMANTIC_EXCLUDE and \
SCOUT_SEMANTIC_INCLUDE take the same globs, separated by semicolons, for one run. A change to \
either list re-embeds the workspace one time. A content hash cannot see which files hold \
chunks, so the store version includes the filter.
- Results carry workspace-relative, forward-slash paths by default (pathStyle: absolute \
to override), 1-based line/column, and trimmed previews — never whole files.
- `server_status` reports index/watcher/tier health; \
`sync {full: true}` forces a full rescan (queries self-flush pending changes, so plain \
sync is rarely needed). indexRevision counts applied *changes*, so it stays 0 on a workspace \
nothing has edited yet — indexedFiles, not indexRevision, tells you the index is populated.
- `server_status.watcher` also reports whether the index is advancing: \
applyInFlightSeconds (an apply running now), backlogAgeSeconds (how long the open batch has \
waited), and secondsSinceLastApply. Every other call drains through the same apply, so a stuck \
apply blocks them all while server_status still answers — read watcher.stalled before reading a \
fast server_status as a healthy one. When it trips, watcher.stalledReason and meta.degraded say \
what is stuck; restarting the server is the recovery.
- `load {root}` replaces the active set with one root. Alternatively, supply roots: [{root, semantic}] for several roots.
Supply exactly one form. Top-level semantic is valid only beside root. Runtime roots require absolute directory paths.
mode: replace is the default. mode: add updates named roots and retains unnamed roots. Each named root reloads its configuration.
For add, omitted semantic preserves that root's runtime override. semantic: null clears it. A boolean sets the override.
New roots and replace use the startup semantic override, then root configuration, then the default off setting.
The runtime override takes precedence. Roots outside every startup root's family require acknowledge: true.
Scout validates the complete request before publication. Failure retains membership and generation. A same-store replacement can freeze its old semantic writer.
Retry load to restore that tier. Existing requests retain their captured root set until they finish.
`unload {rootIds}` removes selected roots. Omit rootIds to remove all roots. An empty unloaded set makes all-root unload idempotent.
Membership or effective configuration changes advance generation. A no-op add retains generation and saved fuzzy pages.
Scout does not follow changes to the client's workspace automatically. Call load after a worktree switch.
- Multi-root strict search uses one deadline, parse allowance, result limit, and deterministic rootId/path order.
Counts cover the complete selected union before pagination. data.coverage.roots reports each root, including roots that the scan did not visit.
A complete resumed leg covers its suffix. Its continuation validates the earlier prefixes across roots within the shared deadline.
An unreadable file or lost grammar coverage prevents an absence claim. Ranked fuzzy search collects candidates globally before pagination.
The candidate limit and deadline can exclude additional candidates. A saved fuzzy page preserves its original global ranking.
- Explicit semantic search uses enabled roots. semanticSelection reports requested, eligible, searched, and disabled root IDs.
Ready compatible roots share one global dense and lexical ranking. Sparse scores use statistics from the owned, scoped union.
If an enabled root is unavailable, warm, or incompatible, the complete selected set receives lexical fallback.
auto uses semantic only when every selected root is enabled, ready, and compatible. Per-root coverage reports semantic state.
- `sync {rootIds, full}` targets selected roots. Omit rootIds to target all roots. Multi-root sync uses limits.sync-budget-ms, default 60000.
The deadline includes admission, freshness, and full membership scans. Full sync serializes with load and unload.
A failed full walk retains its old file membership. Per-root results report failure, pending changes, and recovery guidance.
Retry failed roots. Full sync can retain completed roots when another root fails.
- `changed_symbols` resolves a diff to the declarations it changed, for review. Supply each hunk \
with both sides' full file text inline, and a range on whichever side changed. A declaration is \
added only when the other side's whole file lacks it, removed for the mirror, else unknown. So an \
inserted line reads as a change to its function, not a new one. Omit a side only when the file did \
not exist there. A rename carries both paths in one hunk, and each result adds the nearest \
externally-addressable ancestor when it differs from the innermost. Scout is structural, so it \
never emits body-only or signature-changed, carries no stable symbol key, and reports no blast radius.
- `send_feedback` is disabled. Scout is frozen, so no release build has a feedback endpoint and the \
tool sends nothing. It stays listed so that existing client configurations keep working. \
`server_status.feedback` reports the reason.
- scout never mutates workspace source. Its only writes are its own state under \
.glider/scout/ and ~/.glidermcp.";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_grammar_list_is_interpolated_not_written_out() {
        let text = OPERATING_GUIDE.as_str();
        // Not a bare `{` check: the text legitimately contains `symbol{…}` and
        // `sync {full: true}`.
        for placeholder in ["{grammars}", "{kinds-by-grammar}"] {
            assert!(!text.contains(placeholder), "{placeholder} left unfilled");
        }
        for cap in scout_structural::capabilities() {
            assert!(
                text.contains(cap.grammar),
                "instructions omit '{}'",
                cap.grammar
            );
            for kind in cap.kinds {
                assert!(
                    text.contains(kind),
                    "{}: instructions omit kind '{kind}'",
                    cap.grammar
                );
            }
        }
        // The template must stay free of hand-written grammar names, or linking a
        // grammar would leave the model reading a list that no longer matches.
        // `rust`/`csharp` are exempt: they appear in the pattern example and the
        // federation rule, which are not coverage claims.
        for grammar in scout_structural::supported_grammars() {
            if grammar == "rust" || grammar == "csharp" {
                continue;
            }
            assert!(
                !INSTRUCTIONS_TEMPLATE.contains(grammar),
                "template hard-codes '{grammar}'; interpolate it instead"
            );
        }
    }

    #[test]
    fn the_template_holds_no_doubled_braces() {
        // This template is a plain string that `replace` fills in. It is not a
        // `format!` string, so `{{` reaches the client as two braces. A code
        // example copied from `schemas.rs`, which does use `format!`, arrived
        // here with its braces escaped and shipped a pattern nobody can run.
        assert!(
            !OPERATING_GUIDE.contains("{{") && !OPERATING_GUIDE.contains("}}"),
            "escaped braces reach the client verbatim: {}",
            OPERATING_GUIDE
                .lines()
                .filter(|l| l.contains("{{") || l.contains("}}"))
                .collect::<Vec<_>>()
                .join(" | ")
        );
    }

    #[test]
    fn the_template_leaves_no_placeholder_unfilled() {
        // A renamed placeholder would otherwise reach the client as literal
        // `{grammars}`, which reads as a bug in the server to whoever gets it.
        for placeholder in ["{grammars}", "{kinds-by-grammar}"] {
            assert!(
                !OPERATING_GUIDE.contains(placeholder),
                "'{placeholder}' was never replaced"
            );
        }
    }
}

#[cfg(test)]
mod handshake_tests {
    #[test]
    fn each_handshake_paragraph_has_at_most_six_sentences() {
        for paragraph in super::SERVER_INSTRUCTIONS.split("\n\n") {
            let sentences = paragraph
                .split_terminator('.')
                .filter(|s| !s.trim().is_empty())
                .count();
            assert!(
                sentences <= 6,
                "paragraph has {sentences} sentences: {paragraph}"
            );
        }
    }

    #[test]
    fn no_text_invites_feedback_that_nobody_receives() {
        for text in [super::SERVER_INSTRUCTIONS, super::OPERATING_GUIDE.as_str()] {
            assert!(text.contains("frozen"));
            assert!(text.contains("sends nothing"));
            assert!(!text.contains("unasked"));
            assert!(!text.contains("wait to be asked"));
        }
    }
}
