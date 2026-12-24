//! Wire schema v1 (the feedback service contract), applied on the client exactly as the worker's
//! `schema.ts` applies it: a report this module accepts must never become a `400`.
//!
//! Patterns anchor with `\A` and `\z` rather than `^` and `$`, because `$` also matches before a
//! trailing line feed and the worker's does not.

use super::{Input, Report};
use regex::Regex;
use std::sync::LazyLock;
use unicode_normalization::UnicodeNormalization;

pub const CATEGORIES: &[&str] = &["missing-capability", "bad-output", "error", "praise"];

/// The message limit counts Unicode scalar values after NFC normalization: not UTF-16 code units
/// and not grapheme clusters. In Rust `chars().count()` is already that unit.
pub const MAX_MESSAGE_SCALARS: usize = 500;
pub const MAX_OTHER_SERVERS: usize = 8;

static VERSION_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A[A-Za-z0-9_.+-]{1,32}\z").unwrap());
static TOOL_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\A[a-z0-9_]{1,64}\z").unwrap());
// No slash, backslash, or colon: a path or a URL must not be able to pass as an agent name.
static AGENT_NAME_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A[A-Za-z0-9 ._+-]{1,64}\z").unwrap());
static MCP_SERVER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A[a-z0-9_-]{1,32}\z").unwrap());
static GUID_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\A[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}\z")
        .unwrap()
});

/// A field that failed, and the rule it failed, so the agent fixes the right one.
#[derive(Debug)]
pub struct Invalid {
    pub field: &'static str,
    pub detail: String,
}

pub fn is_guid(value: &str) -> bool {
    GUID_RE.is_match(value)
}

/// The rule `productVersion` and `runtime` share.
pub fn is_version_or_runtime(value: &str) -> bool {
    VERSION_RE.is_match(value)
}

pub fn scalar_len(value: &str) -> usize {
    value.chars().count()
}

/// NFC first, so the same text composed two ways measures and fingerprints identically on every
/// client; then the length; then the control characters. Tab and line feed are the two a written
/// report legitimately carries. Refusing the rest also keeps a carriage return out of the text
/// the scrubber sees, where the two sides' line anchors would otherwise have to agree.
pub fn normalize_message(raw: &str) -> Result<String, String> {
    let message: String = raw.nfc().collect();
    let length = scalar_len(&message);
    if !(1..=MAX_MESSAGE_SCALARS).contains(&length) {
        return Err(format!(
            "message must be 1 to {MAX_MESSAGE_SCALARS} characters; it has {length}"
        ));
    }
    for c in message.chars() {
        if c == '\t' || c == '\n' {
            continue;
        }
        if c <= '\u{1F}' || ('\u{7F}'..='\u{9F}').contains(&c) {
            return Err(
                "message contains a control character; only tab and line feed are allowed".into(),
            );
        }
    }
    Ok(message)
}

/// An optional field given as an empty string is absent, exactly as an omitted one is.
fn optional(value: Option<String>) -> Option<String> {
    value.filter(|v| !v.is_empty())
}

pub fn validate(input: Input) -> Result<Report, Invalid> {
    let category = match CATEGORIES.iter().find(|c| **c == input.category) {
        Some(c) => (*c).to_string(),
        None => {
            return Err(Invalid {
                field: "category",
                detail: format!("category must be one of {}", CATEGORIES.join(", ")),
            });
        }
    };

    let message = normalize_message(&input.message).map_err(|detail| Invalid {
        field: "message",
        detail,
    })?;

    let related_tool = optional(input.related_tool);
    if let Some(value) = &related_tool
        && !TOOL_RE.is_match(value)
    {
        return Err(Invalid {
            field: "relatedTool",
            detail: "relatedTool must be 1 to 64 lowercase letters, digits, or underscores, for example find".into(),
        });
    }

    let harness = optional(input.harness);
    if let Some(value) = &harness
        && !AGENT_NAME_RE.is_match(value)
    {
        return Err(Invalid {
            field: "harness",
            detail: "harness must be 1 to 64 characters of letters, digits, spaces, and . _ + -"
                .into(),
        });
    }

    let model = optional(input.model);
    if let Some(value) = &model
        && !AGENT_NAME_RE.is_match(value)
    {
        return Err(Invalid {
            field: "model",
            detail: "model must be 1 to 64 characters of letters, digits, spaces, and . _ + -"
                .into(),
        });
    }

    let servers = input.other_mcp_servers;
    if servers.len() > MAX_OTHER_SERVERS {
        return Err(Invalid {
            field: "otherMcpServers",
            detail: format!("otherMcpServers holds at most {MAX_OTHER_SERVERS} names"),
        });
    }
    for server in &servers {
        if !MCP_SERVER_RE.is_match(server) {
            return Err(Invalid {
                field: "otherMcpServers",
                detail:
                    "each otherMcpServers name must be 1 to 32 lowercase letters, digits, - or _"
                        .into(),
            });
        }
    }

    Ok(Report {
        category,
        message,
        related_tool,
        harness,
        model,
        other_mcp_servers: servers,
    })
}

/// Every string the agent wrote, in the order the worker checks them. The scrubber runs on all of
/// them: `harness` and `model` reach the public issue too.
pub fn authored_strings(report: &Report) -> Vec<(&'static str, &str)> {
    let mut fields: Vec<(&'static str, &str)> = vec![("message", report.message.as_str())];
    if let Some(v) = &report.related_tool {
        fields.push(("relatedTool", v));
    }
    if let Some(v) = &report.harness {
        fields.push(("harness", v));
    }
    if let Some(v) = &report.model {
        fields.push(("model", v));
    }
    for server in &report.other_mcp_servers {
        fields.push(("otherMcpServers", server));
    }
    fields
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(message: &str) -> Input {
        Input {
            category: "praise".into(),
            message: message.into(),
            related_tool: None,
            harness: None,
            model: None,
            other_mcp_servers: Vec::new(),
        }
    }

    #[test]
    fn the_message_limit_counts_scalars_after_nfc() {
        // "e" plus a combining acute accent composes to one scalar, and the wire carries the
        // composed form.
        let composed = normalize_message("e\u{301}").unwrap();
        assert_eq!(composed, "\u{e9}");
        assert_eq!(scalar_len(&composed), 1);

        // Each astral code point is one scalar and two UTF-16 units: a UTF-16 length would refuse
        // this at 250.
        let astral: String = "\u{1F600}".repeat(500);
        assert!(normalize_message(&astral).is_ok());
        let over = format!("{astral}x");
        assert!(normalize_message(&over).unwrap_err().contains("501"));
    }

    #[test]
    fn an_empty_message_is_refused() {
        assert!(normalize_message("").is_err());
    }

    #[test]
    fn only_tab_and_line_feed_survive() {
        assert!(normalize_message("tab\there").is_ok());
        assert!(normalize_message("line\nfeed").is_ok());
        for bad in [
            "carriage\rreturn",
            "nul\0char",
            "back\u{8}space",
            "unit\u{1F}sep",
            "delete\u{7F}char",
            "c1\u{85}control",
            "c1\u{9F}control",
        ] {
            assert!(
                normalize_message(bad).is_err(),
                "should be refused: {bad:?}"
            );
        }
    }

    #[test]
    fn an_unknown_category_names_the_field() {
        let mut i = input("fine");
        i.category = "complaint".into();
        let e = validate(i).err().expect("refused");
        assert_eq!(e.field, "category");
        assert!(e.detail.contains("missing-capability"));
    }

    #[test]
    fn every_field_pattern_matches_the_workers() {
        for tool in ["Find", "find-code", "a/b", "find code"] {
            let mut i = input("fine");
            i.related_tool = Some(tool.into());
            assert_eq!(validate(i).err().expect("refused").field, "relatedTool");
        }
        // A path or a URL must not pass as an agent name.
        for name in ["claude-code/2.1.0", "C:\\agent", "agent:2"] {
            let mut i = input("fine");
            i.harness = Some(name.into());
            assert_eq!(validate(i).err().expect("refused").field, "harness");
            let mut i = input("fine");
            i.model = Some(name.into());
            assert_eq!(validate(i).err().expect("refused").field, "model");
        }
        // `$` would also match before a trailing line feed; `\z` does not, and neither does the
        // worker's anchor.
        let mut i = input("fine");
        i.harness = Some("claude-code 2.1.0\n".into());
        assert_eq!(validate(i).err().expect("refused").field, "harness");
    }

    #[test]
    fn other_mcp_servers_caps_at_eight_and_checks_each_name() {
        let mut i = input("fine");
        i.other_mcp_servers = (0..9).map(|n| format!("server{n}")).collect();
        let e = validate(i).err().expect("refused");
        assert_eq!(e.field, "otherMcpServers");
        assert!(e.detail.contains('8'));

        let mut i = input("fine");
        i.other_mcp_servers = vec!["Glider".into()];
        assert_eq!(validate(i).err().expect("refused").field, "otherMcpServers");

        let mut i = input("fine");
        i.other_mcp_servers = vec!["glider".into(), "tglider".into()];
        assert_eq!(validate(i).unwrap().other_mcp_servers.len(), 2);
    }

    #[test]
    fn an_optional_field_given_empty_is_absent() {
        let mut i = input("fine");
        i.related_tool = Some(String::new());
        i.harness = Some(String::new());
        i.model = Some(String::new());
        let report = validate(i).unwrap();
        assert!(report.related_tool.is_none());
        assert!(report.harness.is_none());
        assert!(report.model.is_none());
    }

    #[test]
    fn authored_strings_lists_every_agent_field_in_worker_order() {
        let mut i = input("m");
        i.related_tool = Some("find".into());
        i.harness = Some("claude-code 2.1.0".into());
        i.model = Some("claude-opus-5".into());
        i.other_mcp_servers = vec!["glider".into(), "tglider".into()];
        let report = validate(i).unwrap();
        let names: Vec<&str> = authored_strings(&report).iter().map(|(n, _)| *n).collect();
        assert_eq!(
            names,
            vec![
                "message",
                "relatedTool",
                "harness",
                "model",
                "otherMcpServers",
                "otherMcpServers"
            ]
        );
    }

    #[test]
    fn guid_and_version_rules_match_the_wire() {
        assert!(is_guid("11111111-1111-1111-1111-111111111111"));
        assert!(!is_guid("11111111-1111-1111-1111-11111111111"));
        assert!(is_version_or_runtime("3.2.0"));
        assert!(is_version_or_runtime("native"));
        assert!(!is_version_or_runtime("3.2.0 (nightly)"));
    }
}
