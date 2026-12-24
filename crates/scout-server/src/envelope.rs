//! The response envelope every scout tool returns (scout-architecture.md):
//! `{ success, data, meta { durationMs, partial, degraded, indexRevision }, error }`.
//! `success: true` with zero matches is a valid empty result; `success: false`
//! is reserved for operation failure (invariant 2).

use serde_json::{Value, json};
use std::time::Instant;

pub struct Meta {
    pub started: Instant,
    pub partial: bool,
    pub degraded: Option<String>,
    pub index_revision: u64,
    /// The workspace generation this answer was produced under. Captured from the
    /// state that served the call (or the live global for a lifecycle/unloaded
    /// response), *not* re-read at serialization time: a concurrent `load` can
    /// swap the workspace and bump the global between when a tool selects its
    /// state and when it serializes, so reading the global here would stamp an
    /// old-root answer with the new generation and defeat the field's purpose.
    pub generation: u64,
    /// The structured `meta.semantic`: `{ state, reason?, percentComplete?,
    /// etaSeconds? }`, attached only when a `find` involved the semantic tier
    /// (requested or degraded from it). `None` — and omitted from the JSON — for
    /// every response that never touched the tier, so a plain grep stays clean.
    pub semantic: Option<Value>,
    /// Opaque identity for offset pages, including content edits and process lifetime.
    pub page_identity: Option<String>,
    /// Revisions of the selected roots in a multi-root answer.
    pub root_revisions: Option<Value>,
}

impl Meta {
    pub fn new(index_revision: u64, generation: u64) -> Meta {
        Meta::since(index_revision, generation, Instant::now())
    }

    /// A `Meta` whose `durationMs` is measured from an earlier `started`, so a
    /// tool that does real work before rendering a nested response (e.g. `load`
    /// answering with the new `server_status`) reports the whole elapsed time
    /// rather than just the serialization that followed.
    pub fn since(index_revision: u64, generation: u64, started: Instant) -> Meta {
        Meta {
            started,
            partial: false,
            degraded: None,
            index_revision,
            generation,
            semantic: None,
            page_identity: None,
            root_revisions: None,
        }
    }

    fn to_json(&self) -> Value {
        let mut meta = json!({
            "durationMs": self.started.elapsed().as_millis() as u64,
            "partial": self.partial,
            "degraded": self.degraded,
            "indexRevision": self.index_revision,
            "generation": self.generation,
        });
        // Present only when the call involved the semantic tier, so it does not
        // clutter a plain lexical answer.
        if let Some(semantic) = &self.semantic {
            meta["semantic"] = semantic.clone();
        }
        if let Some(identity) = &self.page_identity {
            meta["pageIdentity"] = json!(identity);
        }
        if let Some(revisions) = &self.root_revisions {
            meta["rootRevisions"] = revisions.clone();
        }
        meta
    }
}

pub fn ok(data: Value, meta: &Meta) -> String {
    json!({ "success": true, "data": data, "meta": meta.to_json(), "error": null }).to_string()
}

pub fn fail(message: &str, meta: &Meta) -> String {
    fail_with_data(Value::Null, message, meta)
}

/// A failure that still has something to report.
///
/// [`fail`] answers "the operation failed" and nothing else, which is right for a bad regex.
/// `send_feedback` refuses a report with a machine-readable reason, the field to fix, and how
/// many reports the session has left; the scrubber's whole design is that the answer names the
/// reason so the agent can rewrite. A caller that reads only `error` can act on none of it.
/// `success: false` keeps its meaning (invariant 2) and `meta` stays scout's, so a refusal still
/// carries the index revision.
pub fn fail_with_data(data: Value, message: &str, meta: &Meta) -> String {
    json!({ "success": false, "data": data, "meta": meta.to_json(), "error": message }).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn envelope_shapes() {
        let meta = Meta::new(7, 1);
        let ok_env: Value = serde_json::from_str(&ok(json!({"matches": []}), &meta)).unwrap();
        assert_eq!(ok_env["success"], true);
        assert!(ok_env["error"].is_null());
        assert_eq!(ok_env["meta"]["indexRevision"], 7);
        assert_eq!(ok_env["meta"]["generation"], 1);
        assert_eq!(ok_env["meta"]["partial"], false);
        assert!(ok_env["meta"]["degraded"].is_null());

        let mut meta = Meta::new(7, 1);
        meta.partial = true;
        meta.degraded = Some("semantic tier unavailable: no model; answered lexically".into());
        let fail_env: Value = serde_json::from_str(&fail("invalid regex", &meta)).unwrap();
        assert_eq!(fail_env["success"], false);
        assert_eq!(fail_env["error"], "invalid regex");
        assert!(fail_env["data"].is_null());
        assert_eq!(fail_env["meta"]["partial"], true);

        // A refusal that carries its reason is still a failure, and still carries scout's meta.
        let meta = Meta::new(9, 3);
        let refused: Value = serde_json::from_str(&fail_with_data(
            json!({"refused": {"reason": "path", "field": "message"}}),
            "message: the text contains a file path",
            &meta,
        ))
        .unwrap();
        assert_eq!(refused["success"], false);
        assert_eq!(refused["data"]["refused"]["reason"], "path");
        assert_eq!(refused["meta"]["indexRevision"], 9);
        assert!(refused["error"].as_str().unwrap().contains("file path"));
    }
}
