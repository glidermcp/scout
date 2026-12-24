//! The client half of the privacy boundary: a port of the worker's `scrub.ts`
//! (not part of this repository). The product scrubs before it sends, and
//! the worker scrubs again, because a defect in a client sanitizer must not
//! publish a path or a secret.
//!
//! It REJECTS; it does not redact. A redacted message hides that the agent tried
//! to send code, and it teaches the agent nothing. The reason is machine-readable
//! so the agent can rephrase.
//!
//! Three constructs mean different things in JavaScript and in Rust, and every
//! one of them would make this client accept text the worker refuses:
//!
//! * `\b` is ASCII-only in JavaScript and Unicode-aware here. `README.md` followed
//!   by a non-Latin letter is a path to the worker and would not be one here.
//!   [`B`] is JavaScript's definition.
//! * `\s` is a fixed list in JavaScript. Rust's `\p{White_Space}` lacks U+FEFF,
//!   which JavaScript counts. [`WS`] is written out.
//! * `/m` anchors break on CR, U+2028 and U+2029 as well as LF in JavaScript;
//!   Rust's `(?m)` breaks on LF alone. [`LS`] and [`LE`] are written out.
//!
//! The patterns below are the worker's, in the worker's order, with the worker's
//! weights, so the two can be diffed line by line.

use regex::Regex;
use std::sync::LazyLock;

pub const PATH: &str = "path";
pub const SECRET: &str = "secret";
pub const STACK_TRACE: &str = "stack-trace";
pub const CODE: &str = "code";

/// JavaScript's ASCII-only word boundary.
const B: &str = r"(?-u:\b)";
/// JavaScript's `\s`, written out.
const WS: &str = r"[\t\n\x0B\x0C\r\u{2028}\u{2029}\u{FEFF}\p{Zs}]";
/// JavaScript's `\S`, written out.
const NWS: &str = r"[^\t\n\x0B\x0C\r\u{2028}\u{2029}\u{FEFF}\p{Zs}]";
/// A JavaScript `/m` line start. It consumes the terminator, which is harmless: every use is a
/// containment test, never a capture.
const LS: &str = r"(?:^|[\n\r\u{2028}\u{2029}])";
/// A JavaScript `/m` line end.
const LE: &str = r"(?:[\n\r\u{2028}\u{2029}]|$)";
/// The worker's `(^|[\s"'`([{<])`: the start of the text, or a delimiter before the match.
const START: &str = "(?:^|[\\t\\n\\x0B\\x0C\\r\\u{2028}\\u{2029}\\u{FEFF}\\p{Zs}\"'`(\\[{<])";

/// Compiles one worker pattern, expanding the constructs that do not mean the same thing here.
fn js(pattern: &str) -> Regex {
    let expanded = pattern
        .replace("%START%", START)
        .replace("%LS%", LS)
        .replace("%LE%", LE)
        .replace(r"\b", B)
        .replace(r"\S", NWS)
        .replace(r"\s", WS);
    Regex::new(&expanded).expect("scrubber pattern compiles")
}

/// A filesystem path in any of the shapes a report can carry.
///
/// The hard part is prose: "and/or", "input/output", and "TypeScript/JavaScript" are not paths,
/// while "src/private/customer.txt" and "views/page.vue" are. Two general rules separate them —
/// two or more separators, or one separator with a `name.ext` final segment — and a third rule
/// catches a bare file name, which needs an extension list because "e.g" and "vs." would
/// otherwise match it.
static PATH_RES: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        // Windows drive root or UNC share.
        r"[A-Za-z]:[\\/]",
        r"\\\\[A-Za-z0-9_.-]+\\",
        // Absolute, explicitly relative, or home-relative.
        r"%START%/[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]",
        r"%START%\.{1,2}[\\/][A-Za-z0-9_.-]",
        r"%START%~[\\/][A-Za-z0-9_.-]",
        // Two or more separators: "src/private/customer" is a path, whatever it ends with.
        r"[A-Za-z0-9_.-]+[\\/][A-Za-z0-9_.-]+[\\/][A-Za-z0-9_.-]+",
        // One separator whose last segment is a file name. The name part before the dot is
        // required, so "C#/.NET" stays prose while "views/page.vue" does not.
        r"[A-Za-z0-9_.-]+[\\/][A-Za-z0-9_-]+\.[A-Za-z][A-Za-z0-9]{0,7}\b",
        // A bare dotfile. The shape ".name" also covers prose (".NET", ".com", "e.g."), so this
        // is a list of the dotfiles a report realistically names, plus the two generic shapes.
        r"(?i)%START%\.(env|gitignore|gitattributes|gitmodules|dockerignore|editorconfig|npmrc|nvmrc|yarnrc|babelrc|prettierrc|eslintrc|sops\.ya?ml|vscode|idea|ssh|aws|config)\b",
        r"(?i)%START%\.[a-z][a-z0-9_-]*(rc|ignore)\b",
        // A bare file name with a known extension, which is a path fragment without a separator.
        r"(?i)\b[A-Za-z0-9_-]+\.(cs|csproj|vbproj|fsproj|sln|slnx|props|targets|ts|tsx|js|jsx|mjs|cjs|vue|svelte|rs|py|go|java|kt|rb|php|swift|c|h|cpp|hpp|sql|json|jsonc|ya?ml|toml|ini|cfg|conf|env|xml|md|txt|log|lock|sh|ps1|psm1|bat|cmd|dockerfile|gradle|pem|key|crt|pfx)\b",
    ]
    .iter()
    .map(|p| js(p))
    .collect()
});

/// Credentials. Known token prefixes first, then secret-shaped assignments, then long
/// high-entropy runs, which prose does not produce.
static SECRET_RES: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        r"\b(gh[pousr]_[A-Za-z0-9]{16,}|github_pat_[A-Za-z0-9_]{20,})",
        r"\bsk-[A-Za-z0-9-]{16,}",
        r"\bxox[baprs]-[A-Za-z0-9-]{10,}",
        r"\bAKIA[0-9A-Z]{12,}",
        r"\bAIza[0-9A-Za-z_-]{20,}",
        r"\beyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}",
        r"-----BEGIN [A-Z ]*PRIVATE KEY-----",
        r"(?i)\b(api[_-]?key|secret|token|password|passwd|pwd|credential|authorization|bearer)\b\s*[:=]\s*\S",
        r"\b[A-Za-z0-9+/_-]{40,}={0,2}\b",
    ]
    .iter()
    .map(|p| js(p))
    .collect()
});

/// A stack trace or an exception dump.
static STACK_RES: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        r"%LS%\s*at\s+\S",
        r"\b[A-Za-z_][A-Za-z0-9_.]*(Exception|Error)\b\s*:",
        r"Traceback \(most recent call last\)",
        r"(?i)--- End of (inner exception )?stack trace",
        r"\bat \S+ \([^)]*:\d+:\d+\)",
        r#"%LS%\s*File "[^"]+", line \d+"#,
    ]
    .iter()
    .map(|p| js(p))
    .collect()
});

/// Source code, scored rather than matched. The path, secret, and stack rules do not cover a
/// plain snippet such as `if (ready) return value;`, which the public page promises to reject,
/// and no single pattern separates code from prose without refusing legitimate reports. Each
/// signal adds weight and the total decides.
///
/// This is a heuristic and the spec says so: it refuses text that reads as code. It cannot prove
/// that a message holds none.
static CODE_SIGNALS: LazyLock<Vec<(Regex, u32)>> = LazyLock::new(|| {
    [
        (r"[{}]", 1),
        (r";\s*%LE%", 1),
        (r"(=>|->|::|&&|\|\||===|!==|\+=|\?\.)", 1),
        // A plain assignment or comparison between two identifiers. Without this, an ordinary
        // statement such as `userEmail = customer.Email;` scored only its semicolon and passed.
        (r#"[A-Za-z_)\]]\s*(=|==|!=|<=|>=|-=|\*=|/=)\s*[A-Za-z0-9_"'`(\[]"#, 2),
        (
            r"\b(if|for|while|switch|catch|foreach|function|def|class|struct|impl|return|await|async|const|let|var|public|private|protected|static|import|export|from|using|namespace)\b\s*[({:]",
            2,
        ),
        (r"[A-Za-z_][A-Za-z0-9_]*\s*\([^)]*\)\s*[{;]", 2),
        (
            r"%LS%\s*(#include|#!|@[A-Za-z]+\(|package\s+[a-z]|import\s+[A-Za-z{])",
            2,
        ),
        (r"(?i)</?[a-z][a-z0-9-]*(\s[^<>]*)?>", 2),
        (r"%LS%\s*(//|/\*|\*\s|#\s)", 1),
    ]
    .iter()
    .map(|(p, w)| (js(p), *w))
    .collect()
});

const CODE_THRESHOLD: u32 = 3;

fn looks_like_code(value: &str) -> bool {
    let mut score = 0;
    for (re, weight) in CODE_SIGNALS.iter() {
        if re.is_match(value) {
            score += weight;
        }
        if score >= CODE_THRESHOLD {
            return true;
        }
    }
    false
}

/// The refusal reason for one string, or `None` when it is clean.
///
/// The order decides only the reported reason, not the decision: a path is the most actionable
/// thing to tell an agent about, and a secret is the most urgent to stop.
pub fn first_reason(value: &str) -> Option<&'static str> {
    if SECRET_RES.iter().any(|re| re.is_match(value)) {
        return Some(SECRET);
    }
    if STACK_RES.iter().any(|re| re.is_match(value)) {
        return Some(STACK_TRACE);
    }
    if PATH_RES.iter().any(|re| re.is_match(value)) {
        return Some(PATH);
    }
    if looks_like_code(value) {
        return Some(CODE);
    }
    None
}

/// Checks every agent-authored string and stops at the first refusal, reporting the reason and
/// the field, so the agent rewrites the right one.
pub fn scrub_all(fields: &[(&'static str, &str)]) -> Option<(&'static str, &'static str)> {
    for (field, value) in fields {
        if let Some(reason) = first_reason(value) {
            return Some((reason, field));
        }
    }
    None
}

/// The worker's explanation for a reason, word for word, so the agent reads one voice.
pub fn explain(reason: &str) -> &'static str {
    match reason {
        PATH => {
            "the text contains a file path; describe the problem without naming files or directories"
        }
        SECRET => {
            "the text contains something shaped like a credential; remove it and describe the problem"
        }
        STACK_TRACE => "the text contains a stack trace; describe the failure in words instead",
        CODE => {
            "the text reads as source code; describe the gap abstractly, for example \"no tool returns the package dependency graph\""
        }
        _ => "the text was refused",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    /// The normative vectors, shared with the worker and with the .NET client. A client that
    /// disagrees with the worker on any of them either publishes text the worker would have
    /// refused, or refuses a report a user may legitimately send.
    ///
    /// `include_str!` rather than a runtime read: the fixture becomes a build dependency, so
    /// editing it rebuilds and re-runs this test.
    const VECTORS: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/scrub-vectors.json"
    ));

    fn vectors() -> Value {
        serde_json::from_str(VECTORS).expect("the shared vectors parse")
    }

    #[test]
    fn every_pattern_compiles() {
        assert_eq!(PATH_RES.len(), 10);
        assert_eq!(SECRET_RES.len(), 9);
        assert_eq!(STACK_RES.len(), 6);
        assert_eq!(CODE_SIGNALS.len(), 9);
    }

    #[test]
    fn the_shared_vectors_decide() {
        let v = vectors();
        let accepted = v["accepted"].as_array().expect("accepted");
        assert!(!accepted.is_empty());
        for value in accepted {
            let text = value.as_str().unwrap();
            assert_eq!(first_reason(text), None, "should be accepted: {text}");
        }

        let refused = v["refused"].as_array().expect("refused");
        assert!(!refused.is_empty());
        for case in refused {
            let text = case["value"].as_str().unwrap();
            let reason = case["reason"].as_str().unwrap();
            assert_eq!(
                first_reason(text),
                Some(reason),
                "should be refused: {text}"
            );
        }

        let fields = v["fields"].as_array().expect("fields");
        assert!(!fields.is_empty());
        for case in fields {
            let pairs: Vec<(&'static str, String)> = case["fields"]
                .as_array()
                .unwrap()
                .iter()
                .map(|f| {
                    let name: &'static str = match f["field"].as_str().unwrap() {
                        "message" => "message",
                        "harness" => "harness",
                        "model" => "model",
                        "relatedTool" => "relatedTool",
                        other => panic!("unexpected field in the vectors: {other}"),
                    };
                    (name, f["value"].as_str().unwrap().to_string())
                })
                .collect();
            let borrowed: Vec<(&'static str, &str)> =
                pairs.iter().map(|(n, v)| (*n, v.as_str())).collect();
            let got = scrub_all(&borrowed).expect("the vector refuses");
            assert_eq!(got.0, case["reason"].as_str().unwrap());
            assert_eq!(got.1, case["field"].as_str().unwrap());
        }
    }

    /// JavaScript's word boundary is ASCII-only. A Unicode-aware one sees no boundary between a
    /// Latin letter and a non-Latin one, so a client that spells it `\b` sends what the worker
    /// refuses. These cases are in the shared fixture too; they are repeated here because they
    /// are the reason this file writes its boundaries out.
    #[test]
    fn ascii_word_boundaries_match_the_workers() {
        assert_eq!(first_reason("crashes on README.md\u{3092}"), Some(PATH));
        assert_eq!(
            first_reason("\u{43f}\u{435}\u{440}\u{435}\u{43c} API_KEY=abcd1234"),
            Some(SECRET)
        );
        assert_eq!(first_reason("\u{30c6}OrderService.cs\u{3092}"), Some(PATH));
    }

    /// U+FEFF is whitespace to JavaScript and not to `\p{White_Space}`, and U+2028 ends a line
    /// for JavaScript's `/m` and not for Rust's.
    #[test]
    fn the_written_out_classes_follow_javascript() {
        assert_eq!(first_reason("\u{FEFF}/etc/passwd/x"), Some(PATH));
        assert_eq!(
            first_reason("prose\u{2028}   at Scout.Server.handle(x)"),
            Some(STACK_TRACE)
        );
    }

    #[test]
    fn the_reason_order_is_secret_then_stack_then_path_then_code() {
        // One string that matches all four rules reports the most urgent one.
        let all =
            "at Foo.Bar(x) ghp_abcdefghijklmnopqrstuvwxyz0123456789 src/a/b.rs if (x) { y(); }";
        assert_eq!(first_reason(all), Some(SECRET));
        // Without the credential, the stack frame wins over the path and the code.
        let stack = "   at Foo.Bar(x)\nsrc/a/b.rs if (x) { y(); }";
        assert_eq!(first_reason(stack), Some(STACK_TRACE));
    }

    #[test]
    fn the_code_score_short_circuits_at_three() {
        // One weight-1 signal alone is prose.
        assert_eq!(first_reason("roughly 2 of 3 calls return nothing"), None);
        // A brace and a terminal semicolon and an assignment reach the threshold.
        assert_eq!(first_reason("count = items.length;"), Some(CODE));
    }

    #[test]
    fn the_explanations_are_the_workers_word_for_word() {
        assert_eq!(
            explain(CODE),
            "the text reads as source code; describe the gap abstractly, for example \"no tool returns the package dependency graph\""
        );
        assert!(explain(PATH).contains("file path"));
        assert!(explain(SECRET).contains("credential"));
        assert!(explain(STACK_TRACE).contains("stack trace"));
    }
}
