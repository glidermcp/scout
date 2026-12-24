//! Hand-authored tool definitions. The input schemas are written to match
//! docs/specs/design/scout-architecture.md byte-for-byte in field names and
//! defaults (no schemars derive — the doc is the contract, snapshot-tested
//! at the wire level by the e2e suite). Annotations implement invariant 11:
//! Lifecycle and sync tools mutate local process or index state. Feedback
//! publishes an authored report. load can provision a model; send_feedback can
//! reach the ingest service. Search and other status tools stay local.

use rmcp::model::{Tool, ToolAnnotations};
use serde_json::json;
use std::sync::Arc;

fn schema(mut v: serde_json::Value) -> Arc<rmcp::model::JsonObject> {
    v["properties"]["responseDetail"] = json!({
        "type": "string", "enum": ["compact", "full"], "default": "compact",
        "description": "compact returns results and actionable state; full includes the original envelope and diagnostics."
    });
    Arc::new(v.as_object().expect("schema literal is an object").clone())
}

/// The shared review-primitives line-range shape: a nullable `{ startLine, endLine }`
/// object, matching glider and tglider so one `changed_symbols` call routes unchanged.
fn range_schema(description: &str) -> serde_json::Value {
    json!({
        "type": ["object", "null"],
        "properties": {
            "startLine": { "type": "integer" },
            "endLine": { "type": "integer" }
        },
        "required": ["startLine", "endLine"],
        "additionalProperties": false,
        "description": description
    })
}

pub fn all_tools() -> Vec<Tool> {
    vec![
        find_tool(),
        server_status_tool(),
        sync_tool(),
        load_tool(),
        unload_tool(),
        changed_symbols_tool(),
        send_feedback_tool(),
    ]
}

pub fn changed_symbols_tool() -> Tool {
    Tool::new(
        "changed_symbols",
        "Resolve the changed line ranges of a diff to the declarations that contain them, across \
         the linked grammars. Supply each hunk with both sides' full file text inline, and a range \
         on whichever side changed. A declaration is added only when the other side's whole file \
         lacks it, removed for the mirror, else unknown. So an inserted line reads as a change to \
         its function, not a new one. Omit a side only when the file did not exist there. A rename \
         carries both paths in one hunk, and each result adds the nearest externally-addressable \
         ancestor when it differs from the innermost. Scout is structural, so it never emits \
         body-only or signature-changed, carries no stable symbol key, and reports no blast radius.",
        schema(json!({
            "type": "object",
            "properties": {
                "hunks": {
                    "type": "array",
                    "description": "Changed regions. Each side that exists supplies its path and full file text; the side that changed also supplies a { startLine, endLine } range (1-based, inclusive).",
                    "items": {
                        "type": "object",
                        "properties": {
                            "beforePath": { "type": ["string", "null"], "description": "Path on the before side; null or omitted only when the file did not exist before (a pure addition)." },
                            "beforeText": { "type": "string", "description": "Full before-side file text; required when beforePath is given." },
                            "beforeRange": range_schema("Optional { startLine, endLine }, 1-based inclusive, into beforeText: the lines changed on this side. Omit for an unchanged before file supplied only as context."),
                            "afterPath": { "type": ["string", "null"], "description": "Path on the after side; null or omitted only when the file did not exist after (a pure deletion)." },
                            "afterText": { "type": "string", "description": "Full after-side file text; required when afterPath is given." },
                            "afterRange": range_schema("Optional { startLine, endLine }, 1-based inclusive, into afterText: the lines changed on this side. Omit for an unchanged after file supplied only as context.")
                        },
                        "additionalProperties": false
                    }
                },
                "skip": { "type": "integer", "default": 0, "description": "Detail page offset over the classified declarations. The summary and totals always cover the whole diff." },
                "take": { "type": "integer", "default": 50, "description": "Detail page size (default 50), clamped to the configured maximum." }
            },
            "required": ["hunks"],
            "additionalProperties": false
        })),
    )
    // Reads supplied text and the workspace only; no source mutation, no network.
    .with_annotations(
        ToolAnnotations::new()
            .read_only(true)
            .destructive(false)
            .open_world(false),
    )
}

pub fn load_tool() -> Tool {
    Tool::new(
        "load",
        "Load explicit roots. replace selects only named roots; add updates named roots and preserves the others. \
         Each root keeps its configuration and index. Outside startup families, pass acknowledge: true. \
         Named roots re-read their configuration. Enabling semantic search can download a model.",
        schema(json!({
            "type": "object",
            "properties": {
                "root": { "type": "string", "description": "Absolute root path. Supply root or roots, never both." },
                "roots": {"type":"array","minItems":1,"maxItems":16,"description":"Root objects. Each accepts an absolute root and optional semantic override.","items":{"type":"object","properties":{"root":{"type":"string"},"semantic":{"type":["boolean","null"],"description":"Boolean overrides this root. Null clears the override. Omitted add preserves an existing override."}},"required":["root"],"additionalProperties":false}},
                "mode":{"type":"string","enum":["replace","add"],"default":"replace","description":"replace selects named roots. add preserves unnamed roots."},
                "acknowledge": { "type": "boolean", "default": false, "description": "Allow named roots outside all startup families." },
                "semantic": { "type": ["boolean","null"], "description": "Legacy root override. Valid only with root. Null restores startup/config precedence." }
            },
            "oneOf":[{"required":["root"],"not":{"required":["roots"]}},{"required":["roots"],"not":{"anyOf":[{"required":["root"]},{"required":["semantic"]}]}}],
            "additionalProperties": false
        })),
    )
    // Repoint → not read-only; local; not destructive. openWorld: semantic:true can
    // start the one-time model download, so this tool can reach the network.
    .with_annotations(
        ToolAnnotations::new()
            .read_only(false)
            .destructive(false)
            .open_world(true),
    )
}

pub fn unload_tool() -> Tool {
    Tool::new(
        "unload",
        "Unload selected rootIds, or all roots when omitted. Unknown, empty, or duplicate selectors refuse the complete request. \
         Existing requests finish before resource retirement. Unloading all roots twice is idempotent.",
        schema(json!({ "type": "object", "properties": {"rootIds":{"type":"array","items":{"type":"string"},"minItems":1,"uniqueItems":true,"description":"Remove these loaded roots. Omit to unload all roots. Unknown IDs refuse the complete request."}}, "additionalProperties": false })),
    )
    // Frees resources rather than destroying user data → not read-only, not destructive.
    .with_annotations(
        ToolAnnotations::new()
            .read_only(false)
            .destructive(false)
            .open_world(false),
    )
}

/// The one tool that leaves the machine. Wire schema v1 of the feedback service contract.
///
/// The description enumerates the three reasons to call it and says praise is not one of them:
/// a model reading "a missing capability, a wrong result, an error, or praise ... call it when
/// you meet one" files a public issue after a good interaction. It promises refusal only for the
/// four shapes the scrubber recognizes; naming a private symbol is an instruction, because no
/// rule separates `OrderService` from `TypeScript`.
pub fn send_feedback_tool() -> Tool {
    Tool::new(
        "send_feedback",
        "Disabled: Scout is frozen and this tool sends nothing. Do not call it.",
        schema(json!({
            "type": "object",
            "properties": {
                "reportId": { "type": "string", "description": "Retry a report from this server session within 29 days. Use its reportId and original authored fields. No additional quota is used." },
                "category": {
                    "type": "string",
                    "enum": ["missing-capability", "bad-output", "error", "praise"],
                    "description": "Report category: missing-capability, bad-output, error, or praise."
                },
                "message": {
                    "type": "string",
                    "minLength": 1,
                    "maxLength": 500,
                    "description": "What you tried to do and could not do, abstractly. 1 to 500 characters. The tool refuses code, paths, source and config file names, secrets, and stack traces, and names the reason. Do not name private symbols."
                },
                "relatedTool": {
                    "type": "string",
                    "description": "The scout tool the report is about, for example find. Optional. 1 to 64 lowercase letters, digits, or underscores."
                },
                "harness": {
                    "type": "string",
                    "description": "Coding agent and its version, for example \"claude-code 2.1.0\". Optional. Letters, digits, spaces, and . _ + - only."
                },
                "model": {
                    "type": "string",
                    "description": "Model that wrote the report, for example \"claude-opus-5\". Optional. Same character rules as harness."
                },
                "otherMcpServers": {
                    "type": "array",
                    "items": { "type": "string" },
                    "maxItems": 8,
                    "description": "Other MCP servers in the session, only when they matter to the report. Up to 8 names of lowercase letters, digits, - and _."
                }
            },
            "required": ["category", "message"],
            "additionalProperties": false
        })),
    )
    // A deliberate publication to an external service: not read-only, and the one open-world tool
    // in scout. Not idempotent either - every call mints a fresh report id, so a repeat publishes
    // a second report.
    .with_annotations(
        ToolAnnotations::new()
            .read_only(false)
            .destructive(false)
            .open_world(true),
    )
}

pub fn find_tool() -> Tool {
    Tool::new(
        "find",
        "Search files, content, symbols, syntax patterns, or semantic meaning. Strict matches scan exhaustively; fuzzy and semantic results are ranked. \
         Multi-root results carry rootId. Loaded descendants own their files, including in parent-only scopes. \
         Automatic routing reports its choice. Check root, complete, reason, and degraded before inferring absence. \
         \n\nUse next for another page or scan leg. Structural patterns must match a whole node, including modifiers. \
         Semantic search uses lexical fallback until ready. Read scout://guide for grammar coverage, pattern examples, and recovery.",
        schema(json!({
            "type": "object",
            "properties": {
                "query": { "type": "string", "description": "The search text, pattern, or path fragment." },
                "target": {
                    "type": "string",
                    "enum": ["auto", "files", "content", "symbols", "structural", "semantic"],
                    "default": "auto",
                    "description": "What to search. auto routes by query shape, except that a strict match (literal|regex|word) routes auto to content."
                },
                "match": {
                    "type": "string",
                    "enum": ["auto", "fuzzy", "literal", "regex", "word"],
                    "default": "auto",
                    "description": "Strict (literal|regex|word: exhaustive) vs fuzzy (ranked). auto: fuzzy for files, literal for content; symbols use a deterministic name match (the native outline is not ranked), not fuzzy. /re/ forces regex, \"quoted\" forces literal. A strict mode, and either marker, also pins target: auto to content."
                },
                "case": {
                    "type": "string",
                    "enum": ["auto", "sensitive", "insensitive"],
                    "default": "auto",
                    "description": "auto = smart-case (sensitive iff the query has an uppercase character)."
                },
                "scope": {
                    "type": "object",
                    "properties": {
                        "rootIds":{"type":"array","items":{"type":"string"},"minItems":1,"uniqueItems":true,"description":"Search these loaded roots. Omitted searches all roots. Unknown IDs refuse the request."},
                        "pathPrefix": { "type": "string", "description": "Workspace-relative directory prefix." },
                        "globs": { "type": "array", "items": { "type": "string" }, "description": "Include globs; prefix with ! to exclude." },
                        "languages": { "type": "array", "items": { "type": "string" }, "description": "Language tokens, e.g. rust, typescript, csharp." }
                    },
                    "additionalProperties": false
                },
                "skip": { "type": "integer", "minimum": 0, "default": 0 },
                "take": { "type": "integer", "minimum": 1, "default": 50, "description": "Clamped to the configured maximum (default 200)." },
                "maxPreviewChars": { "type": "integer", "minimum": 16, "default": 200 },
                "pathStyle": { "type": "string", "enum": ["relative", "absolute"], "default": "relative" },
                "continuationToken": { "type": "string", "description": "Resumes a scan or a saved fuzzy ranking. Use the same query, scope, and presentation options. Do not combine it with skip. Fuzzy snapshots survive file edits and expire after two minutes. Scan tokens are refused after changes to the index or earlier file content. Read scout://guide for cache limits and recovery." }
            },
            "required": ["query"],
            "additionalProperties": false
        })),
    )
    .with_annotations(ToolAnnotations::new().read_only(true).open_world(false).idempotent(true))
}

pub fn server_status_tool() -> Tool {
    Tool::new(
        "server_status",
        "Report each root, effective settings and their source, index health, and semantic readiness. \
         Include process policy, worker limits, license, and telemetry state.",
        schema(json!({ "type": "object", "properties": {}, "additionalProperties": false })),
    )
    .with_annotations(
        ToolAnnotations::new()
            .read_only(true)
            .open_world(false)
            .idempotent(true),
    )
}

pub fn sync_tool() -> Tool {
    Tool::new(
        "sync",
        "Sync selected rootIds, or all roots when omitted. full: true scans membership again. \
         Multi-root sync shares one deadline and reports each root. Retry incomplete roots. Queries also flush pending changes.",
        schema(json!({
            "type": "object",
            "properties": {
                "rootIds":{"type":"array","items":{"type":"string"},"minItems":1,"uniqueItems":true,"description":"Sync these loaded roots. Omitted syncs all roots."},
                "full": { "type": "boolean", "default": false, "description": "false: flush pending changes; true: full re-scan and rebuild." }
            },
            "additionalProperties": false
        })),
    )
    // Deliberate durable index write → not read-only; additive, not destructive.
    .with_annotations(ToolAnnotations::new().read_only(false).destructive(false).open_world(false))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_find_description_reads_as_one_clean_sentence_run() {
        // A line continuation strips the newline and the indent that follows
        // it, so a missing space joins two words and a stray one leaves a gap.
        // An edit here once produced "use          target: symbols. target:
        // symbols returns", which reached every client verbatim.
        let text = find_tool()
            .description
            .expect("find has a description")
            .to_string();
        assert!(
            !text.contains("  "),
            "double space in the find description: {text}"
        );
        assert!(
            !text.contains("target: symbols. target: symbols"),
            "the symbols route is named twice in a row: {text}"
        );
    }

    #[test]
    fn annotations_match_invariant_11() {
        // sync, load, unload, and send_feedback are the non-read-only tools (index writes and
        // repoints, and a deliberate publication). send_feedback and load are the open-world
        // tools: send_feedback reaches an external service, and load{semantic:true} can start the
        // one-time model download.
        for tool in all_tools() {
            let a = tool.annotations.as_ref().expect("every tool annotated");
            let open_world = matches!(tool.name.as_ref(), "send_feedback" | "load");
            assert_eq!(
                a.open_world_hint,
                Some(open_world),
                "{}: openWorld",
                tool.name
            );
            match tool.name.as_ref() {
                "sync" => {
                    assert_eq!(a.read_only_hint, Some(false), "sync is a deliberate write");
                    assert_eq!(a.destructive_hint, Some(false), "sync is additive");
                }
                "load" | "unload" => {
                    assert_eq!(
                        a.read_only_hint,
                        Some(false),
                        "{} changes the workspace",
                        tool.name
                    );
                    assert_eq!(
                        a.destructive_hint,
                        Some(false),
                        "{} frees resources, it does not destroy data",
                        tool.name
                    );
                }
                "send_feedback" => {
                    assert_eq!(
                        a.read_only_hint,
                        Some(false),
                        "send_feedback publishes an issue"
                    );
                    assert_eq!(
                        a.destructive_hint,
                        Some(false),
                        "send_feedback destroys nothing"
                    );
                }
                _ => assert_eq!(a.read_only_hint, Some(true), "{} is read-only", tool.name),
            }
        }
    }

    /// A line continuation strips the newline and the indent after it, so a missing space joins
    /// two words. `find` shipped "use          target: symbols" that way; every description is
    /// held to the rule now, not only that one.
    #[test]
    fn no_tool_description_has_a_double_space() {
        for tool in all_tools() {
            let text = tool
                .description
                .as_ref()
                .unwrap_or_else(|| panic!("{} has a description", tool.name))
                .to_string();
            assert!(
                !text.contains("  "),
                "double space in {}: {text}",
                tool.name
            );
        }
    }

    #[test]
    fn send_feedback_schema_matches_the_wire_contract() {
        let tool = send_feedback_tool();
        let props = &tool.input_schema["properties"];
        for field in [
            "category",
            "message",
            "relatedTool",
            "harness",
            "model",
            "otherMcpServers",
        ] {
            assert!(props.get(field).is_some(), "missing property {field}");
        }
        assert_eq!(
            tool.input_schema["required"],
            json!(["category", "message"])
        );
        assert_eq!(tool.input_schema["additionalProperties"], json!(false));
        assert_eq!(
            props["category"]["enum"],
            json!(crate::feedback::validate::CATEGORIES)
        );
        assert_eq!(
            props["message"]["maxLength"],
            json!(crate::feedback::validate::MAX_MESSAGE_SCALARS)
        );
        assert_eq!(
            props["otherMcpServers"]["maxItems"],
            json!(crate::feedback::validate::MAX_OTHER_SERVERS)
        );
    }

    #[test]
    fn find_schema_matches_contract_fields() {
        let tool = find_tool();
        let props = &tool.input_schema["properties"];
        for field in [
            "query",
            "target",
            "match",
            "case",
            "scope",
            "skip",
            "take",
            "maxPreviewChars",
            "pathStyle",
            "continuationToken",
        ] {
            assert!(props.get(field).is_some(), "find schema field {field}");
        }
        assert_eq!(tool.input_schema["required"], serde_json::json!(["query"]));
        assert_eq!(
            props["pathStyle"]["default"], "relative",
            "workspace-relative FR default"
        );
        assert_eq!(
            props["target"]["enum"],
            serde_json::json!([
                "auto",
                "files",
                "content",
                "symbols",
                "structural",
                "semantic"
            ]),
            "every target accepted from day one (B1 degradation table)"
        );
    }
}

#[cfg(test)]
mod size_tests {
    #[test]
    fn handshake_and_expanded_contract_have_size_budgets() {
        let tools = super::all_tools();
        let instructions = crate::instructions::SERVER_INSTRUCTIONS.len();
        let descriptions: usize = tools
            .iter()
            .map(|t| t.description.as_ref().unwrap().len())
            .sum();
        let wire = serde_json::to_string(&tools).unwrap().len();
        // The client repeats the handshake before each tool. Including the whole
        // schema in the estimate also budgets parameter-description growth.
        assert!(instructions <= 1100, "handshake: {instructions}");
        assert!(descriptions <= 2600, "tool descriptions: {descriptions}");
        assert!(
            wire + instructions * tools.len() <= 20000,
            "expanded estimate: {}",
            wire + instructions * tools.len()
        );
        for tool in tools {
            assert_eq!(
                tool.input_schema["properties"]["responseDetail"]["default"],
                "compact"
            );
        }
    }
}
