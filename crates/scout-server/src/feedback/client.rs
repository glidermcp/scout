//! One synchronous POST per report, and the mapping from the worker's answer to an outcome.
//!
//! The telemetry poster cannot serve this: it maps the response to `()`, and feedback must read
//! `200`, `202`, `422`, `429` and `502` and answer the agent (the feedback service contract).

use super::{Facts, Outcome, Report, not_sent, refusal, scrub, sent};
use serde_json::{Value, json};
use std::time::Duration;

/// Why no answer came back at all.
pub enum Transport {
    Timeout,
    Network,
}

/// The seam. Returns the status code **and** the body, which is the whole reason this client
/// exists. Tests substitute a closure and never touch the network.
pub type Poster = Box<dyn Fn(&str, &str) -> Result<(u16, String), Transport> + Send + Sync>;

/// Long enough for the worker to reach GitHub; the agent is waiting on the answer.
pub const POST_TIMEOUT: Duration = Duration::from_secs(10);

/// `http_status_as_error` defaults to `true` in ureq 3, which turns 422 and 429 into an error and
/// throws away the body this client exists to read. Turning it off is not optional.
pub fn http_poster() -> Poster {
    Box::new(|endpoint: &str, body: &str| {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(POST_TIMEOUT))
            .http_status_as_error(false)
            .build()
            .into();
        match agent
            .post(endpoint)
            .header("content-type", "application/json")
            .send(body)
        {
            Ok(mut response) => {
                let status = response.status().as_u16();
                let text = response.body_mut().read_to_string().unwrap_or_default();
                Ok((status, text))
            }
            Err(ureq::Error::Timeout(_)) => Err(Transport::Timeout),
            Err(_) => Err(Transport::Network),
        }
    })
}

/// The wire envelope (schema 1). Only these fields; the worker drops anything else at projection.
pub fn envelope_json(
    report_id: &str,
    install_id: &str,
    session_id: &str,
    facts: &Facts,
    report: &Report,
) -> String {
    let mut body = json!({
        "schema": 1,
        "reportId": report_id,
        "product": facts.product,
        "productVersion": facts.product_version,
        "installId": install_id,
        "sessionId": session_id,
        "os": facts.os,
        "arch": facts.arch,
        "runtime": facts.runtime,
        "category": report.category,
        "message": report.message,
    });
    let map = body.as_object_mut().expect("object");
    if let Some(v) = &report.related_tool {
        map.insert("relatedTool".into(), json!(v));
    }
    if let Some(v) = &report.harness {
        map.insert("harness".into(), json!(v));
    }
    if let Some(v) = &report.model {
        map.insert("model".into(), json!(v));
    }
    if !report.other_mcp_servers.is_empty() {
        map.insert("otherMcpServers".into(), json!(report.other_mcp_servers));
    }
    body.to_string()
}

fn field<'a>(body: &'a Option<Value>, name: &str) -> Option<&'a str> {
    body.as_ref()?.get(name)?.as_str()
}

/// Maps the worker's answer to an outcome (the feedback service contract).
pub fn map(status: u16, body: &str, report_id: &str, report: Report) -> Outcome {
    let parsed: Option<Value> = serde_json::from_str(body)
        .ok()
        .filter(|v: &Value| v.is_object());
    // Keep the session-minted ID even if the response names another report.
    let answered_id = report_id.to_string();

    match status {
        200 => {
            // A 200 says the request arrived, not that a report was stored and published. An
            // empty body, an HTML page from an intermediary, or an object without the fields
            // proves neither, and answering "filed" with no URL would tell the user the report is
            // public when no issue may exist.
            let worker_status = field(&parsed, "status").unwrap_or_default();
            let issue_url = field(&parsed, "issueUrl").unwrap_or_default();
            let published = worker_status == sent::FILED || worker_status == sent::DUPLICATE;
            if !published || issue_url.is_empty() {
                return Outcome::NotSent {
                    report_id: report_id.to_string(),
                    cause: not_sent::UNCONFIRMED,
                    http_status: Some(status),
                    report,
                };
            }
            let status_word = if worker_status == sent::DUPLICATE {
                sent::DUPLICATE
            } else {
                sent::FILED
            };
            Outcome::Sent {
                report_id: answered_id,
                status: status_word,
                issue_url: Some(issue_url.to_string()),
                report,
            }
        }
        202 => {
            // The same rule as the 200 arm: an answer that names nothing proves nothing. A body an
            // intermediary emptied would otherwise become a durability promise the worker never
            // made.
            let queued = field(&parsed, "status") == Some(sent::QUEUED)
                || field(&parsed, "reportId").is_some_and(super::validate::is_guid);
            if !queued {
                return Outcome::NotSent {
                    report_id: report_id.to_string(),
                    cause: not_sent::UNCONFIRMED,
                    http_status: Some(status),
                    report,
                };
            }
            Outcome::Sent {
                report_id: answered_id,
                status: sent::QUEUED,
                issue_url: None,
                report,
            }
        }
        502 if field(&parsed, "status") == Some(sent::FAILED) => Outcome::Sent {
            report_id: answered_id,
            status: sent::FAILED,
            issue_url: None,
            report,
        },
        422 => {
            let reason = field(&parsed, "reason").unwrap_or(scrub::CODE).to_string();
            let detail = field(&parsed, "detail")
                .map(str::to_string)
                .unwrap_or_else(|| scrub::explain(&reason).to_string());
            Outcome::Refused {
                reason,
                field: field(&parsed, "field").map(str::to_string),
                detail,
                retry_after_seconds: None,
            }
        }
        429 => {
            let retry = parsed
                .as_ref()
                .and_then(|v| v.get("retryAfter"))
                .and_then(Value::as_u64);
            let when = match retry {
                Some(seconds) => format!("try again in {seconds} seconds"),
                None => "try again later".to_string(),
            };
            Outcome::Refused {
                reason: refusal::RATE_LIMITED.to_string(),
                field: None,
                detail: format!("the server applied a rate limit; {when}"),
                retry_after_seconds: retry,
            }
        }
        400 | 413 | 415 => {
            let detail = field(&parsed, "reason")
                .or_else(|| field(&parsed, "error"))
                .unwrap_or("the server rejected the report");
            Outcome::Refused {
                reason: refusal::REJECTED.to_string(),
                field: None,
                detail: format!("the server rejected the report ({status}): {detail}"),
                retry_after_seconds: None,
            }
        }
        _ => Outcome::NotSent {
            report_id: report_id.to_string(),
            cause: not_sent::SERVER_ERROR,
            http_status: Some(status),
            report,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REPORT_ID: &str = "11111111-1111-1111-1111-111111111111";

    fn report() -> Report {
        Report {
            category: "praise".into(),
            message: "no search mode returns callers of a symbol".into(),
            related_tool: None,
            harness: None,
            model: None,
            other_mcp_servers: Vec::new(),
        }
    }

    fn mapped(status: u16, body: &str) -> Outcome {
        map(status, body, REPORT_ID, report())
    }

    /// A 200 alone proves nothing. This is the defect the .NET client shipped: it answered
    /// `success: true` with a null issue URL for every one of these bodies.
    #[test]
    fn a_200_without_a_filed_issue_is_not_sent() {
        for body in [
            "",
            "not json at all",
            "<html>we are down</html>",
            "{",
            "{}",
            r#"{"status":"queued"}"#,
            r#"{"status":"filed"}"#,
            r#"{"status":"filed","issueUrl":""}"#,
            r#"{"issueUrl":"https://example/issues/1"}"#,
        ] {
            match mapped(200, body) {
                Outcome::NotSent {
                    cause, http_status, ..
                } => {
                    assert_eq!(cause, not_sent::UNCONFIRMED, "body: {body}");
                    assert_eq!(http_status, Some(200));
                }
                _ => panic!("a 200 with body {body:?} must not be a sent report"),
            }
        }
    }

    #[test]
    fn a_200_that_names_a_filed_or_duplicate_issue_is_sent() {
        match mapped(
            200,
            r#"{"reportId":"abc","issueUrl":"https://example/issues/1","status":"filed"}"#,
        ) {
            Outcome::Sent {
                report_id,
                status,
                issue_url,
                ..
            } => {
                // "abc" is not a GUID, so the id the caller gets back is the one we minted and
                // sent - the id the worker stored the report under - not the unusable answer.
                assert_eq!(report_id, REPORT_ID);
                assert_eq!(status, sent::FILED);
                assert_eq!(issue_url.as_deref(), Some("https://example/issues/1"));
            }
            _ => panic!("expected a sent report"),
        }
        match mapped(
            200,
            r#"{"issueUrl":"https://example/issues/2","status":"duplicate"}"#,
        ) {
            Outcome::Sent { status, .. } => assert_eq!(status, sent::DUPLICATE),
            _ => panic!("expected a duplicate"),
        }
    }

    /// The wire contract says a report id is a GUID. An answer that breaks it cannot identify the
    /// stored report, so every arm that reports a sent report keeps the minted id instead. A
    /// well-formed answer still wins, so a worker that rewrites the id is not silently ignored.
    #[test]
    fn a_malformed_answered_report_id_never_reaches_the_caller() {
        let cases = [
            (
                200,
                r#"{"reportId":"abc","issueUrl":"https://example/i/1","status":"filed"}"#,
            ),
            (202, r#"{"reportId":"abc","status":"queued"}"#),
            (202, r#"{"reportId":"","status":"queued"}"#),
            (502, r#"{"reportId":"abc","status":"failed"}"#),
        ];
        for (status, body) in cases {
            match mapped(status, body) {
                Outcome::Sent { report_id, .. } => assert_eq!(
                    report_id, REPORT_ID,
                    "a {status} answering a malformed id must keep the minted one: {body:?}"
                ),
                _ => panic!("expected a sent report for {status} {body:?}"),
            }
        }

        const ANSWERED: &str = "44444444-4444-4444-4444-444444444444";
        match mapped(
            200,
            &format!(
                r#"{{"reportId":"{ANSWERED}","issueUrl":"https://example/i/1","status":"filed"}}"#
            ),
        ) {
            Outcome::Sent { report_id, .. } => assert_eq!(report_id, REPORT_ID),
            _ => panic!("a well-formed answered id must win"),
        }
    }

    #[test]
    fn status_codes_map_to_the_documented_outcomes() {
        // A 202 that names nothing is as unproven as a 200 that names nothing.
        for body in ["", "<html>gateway</html>", "{}"] {
            match mapped(202, body) {
                Outcome::NotSent { cause, .. } => assert_eq!(cause, not_sent::UNCONFIRMED),
                _ => panic!("an empty 202 promises no storage: {body:?}"),
            }
        }

        match mapped(
            202,
            r#"{"reportId":"11111111-1111-1111-1111-111111111111","status":"queued"}"#,
        ) {
            Outcome::Sent {
                status, issue_url, ..
            } => {
                assert_eq!(status, sent::QUEUED);
                assert!(issue_url.is_none());
            }
            _ => panic!("202 is a stored report"),
        }

        match mapped(502, r#"{"status":"failed","error":"could not publish"}"#) {
            Outcome::Sent { status, .. } => assert_eq!(status, sent::FAILED),
            _ => panic!("502 with a failed status is stored, not lost"),
        }
        // A 502 that does not name the status is an edge failure, not a stored report.
        assert!(matches!(
            mapped(502, "<html>bad gateway</html>"),
            Outcome::NotSent { .. }
        ));

        match mapped(
            422,
            r#"{"error":"refused","reason":"path","field":"harness","detail":"the text contains a file path"}"#,
        ) {
            Outcome::Refused {
                reason,
                field,
                detail,
                ..
            } => {
                assert_eq!(reason, scrub::PATH);
                assert_eq!(field.as_deref(), Some("harness"));
                assert!(detail.contains("file path"));
            }
            _ => panic!("422 is a refusal"),
        }
        // A 422 without a detail falls back to the worker's own words for that reason.
        match mapped(422, r#"{"reason":"secret"}"#) {
            Outcome::Refused { detail, .. } => assert!(detail.contains("credential")),
            _ => panic!("422 is a refusal"),
        }

        match mapped(429, r#"{"error":"rate limited","retryAfter":86400}"#) {
            Outcome::Refused {
                reason,
                retry_after_seconds,
                detail,
                ..
            } => {
                assert_eq!(reason, refusal::RATE_LIMITED);
                assert_eq!(retry_after_seconds, Some(86400));
                assert!(detail.contains("86400"));
            }
            _ => panic!("429 is a refusal"),
        }
        match mapped(429, "{}") {
            Outcome::Refused {
                retry_after_seconds,
                detail,
                ..
            } => {
                assert!(retry_after_seconds.is_none());
                assert!(detail.contains("later"));
            }
            _ => panic!("429 is a refusal"),
        }

        for (status, body, fragment) in [
            (
                400u16,
                r#"{"error":"invalid report","reason":"invalid harness"}"#,
                "invalid harness",
            ),
            (413, r#"{"error":"too large"}"#, "too large"),
            (415, "", "rejected the report"),
        ] {
            match mapped(status, body) {
                Outcome::Refused { reason, detail, .. } => {
                    assert_eq!(reason, refusal::REJECTED);
                    assert!(detail.contains(fragment), "detail: {detail}");
                }
                _ => panic!("{status} is a client defect, reported as a refusal"),
            }
        }

        for status in [500u16, 503, 418] {
            match mapped(status, "") {
                Outcome::NotSent {
                    cause,
                    http_status,
                    report_id,
                    ..
                } => {
                    assert_eq!(cause, not_sent::SERVER_ERROR);
                    assert_eq!(http_status, Some(status));
                    assert_eq!(report_id, REPORT_ID);
                }
                _ => panic!("{status} stored nothing"),
            }
        }
    }

    #[test]
    fn the_envelope_carries_only_the_wire_fields() {
        let facts = Facts {
            product: "scout",
            product_version: "3.1.0",
            os: "macos",
            arch: "arm64",
            runtime: "native",
        };
        let mut r = report();
        r.related_tool = Some("find".into());
        r.harness = Some("claude-code 2.1.0".into());
        r.model = Some("claude-opus-5".into());
        r.other_mcp_servers = vec!["glider".into()];

        let body = envelope_json(REPORT_ID, "install", "session", &facts, &r);
        let value: Value = serde_json::from_str(&body).unwrap();
        let mut keys: Vec<&str> = value
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec![
                "arch",
                "category",
                "harness",
                "installId",
                "message",
                "model",
                "os",
                "otherMcpServers",
                "product",
                "productVersion",
                "relatedTool",
                "reportId",
                "runtime",
                "schema",
                "sessionId",
            ]
        );
        assert_eq!(value["schema"], 1);
        assert_eq!(value["product"], "scout");
        assert_eq!(value["runtime"], "native");
    }

    #[test]
    fn an_absent_optional_field_is_left_out_of_the_envelope() {
        let facts = Facts {
            product: "scout",
            product_version: "3.1.0",
            os: "linux",
            arch: "x64",
            runtime: "native",
        };
        let body = envelope_json(REPORT_ID, "install", "session", &facts, &report());
        let value: Value = serde_json::from_str(&body).unwrap();
        for absent in ["relatedTool", "harness", "model", "otherMcpServers"] {
            assert!(value.get(absent).is_none(), "{absent} should be absent");
        }
    }
}
