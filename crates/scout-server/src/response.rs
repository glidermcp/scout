//! Presentation at the MCP boundary. The full envelope remains the internal contract.
use rmcp::model::JsonObject;
use serde_json::{Value, json};

#[derive(Clone, Copy, PartialEq)]
pub enum Detail {
    Compact,
    Full,
}

impl Detail {
    /// Remove the common argument before a tool reads its own arguments.
    pub fn take(args: &mut Option<JsonObject>) -> Result<Self, &'static str> {
        match args.as_mut().and_then(|a| a.remove("responseDetail")) {
            None => Ok(Self::Compact),
            Some(Value::String(s)) if s == "compact" => Ok(Self::Compact),
            Some(Value::String(s)) if s == "full" => Ok(Self::Full),
            _ => Err("'responseDetail' must be 'compact' or 'full'"),
        }
    }
}

pub fn render(name: &str, args: &Option<JsonObject>, detail: Detail, envelope: String) -> String {
    if detail == Detail::Full {
        return envelope;
    }
    let Ok(value) = serde_json::from_str::<Value>(&envelope) else {
        return envelope;
    };
    if value["success"] != true {
        return envelope;
    }
    let data = &value["data"];
    let meta = &value["meta"];
    let mut output = if name == "find" {
        compact_find(data, meta, args)
    } else {
        // Status, diff coverage, and publication outcomes are the requested facts.
        // Do not recursively strip false, null, or empty values from those facts.
        data.clone()
    };
    if let Some(object) = output.as_object_mut() {
        if name != "find" && meta["partial"] == true {
            object.insert("partial".into(), json!(true));
        }
        if !meta["degraded"].is_null() {
            object.insert("degraded".into(), meta["degraded"].clone());
        }
        if !meta["semantic"].is_null() {
            object.insert("semantic".into(), meta["semantic"].clone());
        }
    }
    output.to_string()
}

fn compact_find(data: &Value, meta: &Value, args: &Option<JsonObject>) -> Value {
    let complete = data["exhaustive"] == true && meta["partial"] != true;
    let mut output = json!({
        "root": data["scope"]["root"],
        "complete": complete,
        "matches": data["matches"].as_array().map(|m| m.iter().map(compact_match).collect::<Vec<_>>()).unwrap_or_default()
    });
    let arg = |key: &str| {
        args.as_ref()
            .and_then(|a| a.get(key))
            .and_then(Value::as_str)
    };
    let route = &data["route"];
    if arg("target").unwrap_or("auto") == "auto"
        || arg("match").unwrap_or("auto") == "auto"
        || arg("target") != route["target"].as_str()
        || arg("match") != route["match"].as_str()
        || !meta["degraded"].is_null()
        || matches!(route["tier"].as_str(), Some("semantic" | "hybrid"))
    {
        output["route"] = route.clone();
    }
    if data["roots"].is_array() {
        output["roots"] = data["roots"].clone();
        output["coverage"] = data["coverage"].clone();
        if data["ranking"].is_object() {
            output["ranking"] = data["ranking"].clone();
        }
        if !data["semanticSelection"].is_null() {
            output["semanticSelection"] = data["semanticSelection"].clone();
        }
    }
    if !meta["rootRevisions"].is_null() {
        output["rootRevisions"] = meta["rootRevisions"].clone();
    }
    let coverage = &data["coverage"];
    let root_stops: Vec<_> = coverage["roots"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|root| root["complete"] != true)
        .collect();
    let root_budget = root_stops
        .iter()
        .any(|root| matches!(root["reason"].as_str(), Some("time_budget" | "budget")));
    let root_limit = root_stops.iter().any(|root| {
        !root["stoppedAt"].is_null()
            || matches!(
                root["reason"].as_str(),
                Some("parse_cap" | "candidate_cap" | "scan_limit")
            )
    });
    let fuzzy_partial =
        (route["match"] == "fuzzy" || data["ranking"].is_object()) && meta["partial"] == true;
    let semantic_unavailable = matches!(route["tier"].as_str(), Some("semantic" | "hybrid"))
        && meta["partial"] == true
        && data["matches"].as_array().is_some_and(Vec::is_empty);
    if !complete {
        output["reason"] = if !coverage["stoppedAt"].is_null() {
            json!(if data["continuationToken"].is_string() {
                "time_budget"
            } else {
                "scan_limit"
            })
        } else if root_budget {
            json!("time_budget")
        } else if root_limit {
            json!("scan_limit")
        } else if semantic_unavailable {
            json!("unavailable")
        } else if meta["partial"] == true || (coverage.is_object() && !coverage["roots"].is_array())
        {
            json!("partial_scope")
        } else if route["match"] == "fuzzy"
            || data["ranking"].is_object()
            || matches!(route["tier"].as_str(), Some("semantic" | "hybrid"))
        {
            json!("ranked")
        } else if matches!(
            route["tier"].as_str(),
            Some("treesitter" | "structural" | "mixed")
        ) {
            json!("partial_scope")
        } else {
            json!("unavailable")
        };
        if coverage.is_object() && !coverage["roots"].is_array() {
            output["coverage"] = json!({"scannedFiles": coverage["scannedFiles"], "inScopeFiles": coverage["inScopeFiles"]});
            for field in ["stoppedAt", "resumedFrom"] {
                if !coverage[field].is_null() {
                    output["coverage"][field] = coverage[field].clone();
                }
            }
        }
    } else if !coverage["resumedFrom"].is_null() {
        // A finished suffix is only complete together with the previous legs.
        output["resumedFrom"] = coverage["resumedFrom"].clone();
    }
    if complete && coverage["inScopeFiles"] == 0 && !coverage["roots"].is_array() {
        // A successful scan over no files is not evidence that code is absent.
        output["coverage"] = json!({"scannedFiles": coverage["scannedFiles"], "inScopeFiles": 0});
    }
    if data["continuationToken"].is_string() {
        output["next"] = json!({"continuationToken": data["continuationToken"]});
        if args
            .as_ref()
            .and_then(|a| a.get("skip"))
            .and_then(Value::as_u64)
            .unwrap_or(0)
            > 0
        {
            output["next"]["skip"] = json!(0);
        }
    } else if data["paging"]["hasMore"] == true {
        let returned = data["paging"]["returned"].as_u64().unwrap_or(0);
        let skip = data["paging"]["skip"].as_u64().unwrap_or(0);
        // A resumed scan refuses skip. Do not manufacture an unusable next call.
        // A ranked floor with zero results also offers no forward progress.
        if returned > 0 && arg("continuationToken").is_none() && !fuzzy_partial {
            output["next"] = json!({"skip": skip.saturating_add(returned)});
        }
    }
    if let Some(identity) = meta["pageIdentity"].as_str() {
        output["pageIdentity"] = json!(identity);
    }
    let mut hints: Vec<_> = data["hints"].as_array().into_iter().flatten()
        .filter(|h| !h.as_str().is_some_and(|s| s.starts_with("Pass continuationToken back")))
        .filter_map(|h| {
            let text = h.as_str().unwrap_or_default();
            if text.starts_with("no strict matches") {
                return (route["match"] == "word").then(|| json!("Word search requires a whole word. Use literal for substrings or case: insensitive to ignore case."));
            }
            Some(h.clone())
        }).collect();
    if data["paging"]["hasMore"] == true && output.get("next").is_none() {
        hints.push(json!(if fuzzy_partial {
            "The fuzzy index is incomplete. Discard accumulated pages. Retry without skip after the index is ready."
        } else if arg("continuationToken").is_some() {
            "This scan leg has more matches. Repeat this token with a larger take, or start a narrower search without the token."
        } else {
            "This ranked window has no further results. Narrow the scope or use a strict match for an exhaustive search."
        }));
    }
    if !hints.is_empty() {
        output["hints"] = json!(hints);
    }
    output
}

fn compact_match(value: &Value) -> Value {
    let Some(mut m) = value.as_object().cloned() else {
        return value.clone();
    };
    if let Some(text) = m.remove("preview") {
        m.insert("text".into(), text);
    }
    // These are display annotations. Full mode retains all spans and language tags.
    m.remove("language");
    m.remove("matchSpans");
    if m.get("column") == Some(&json!(1)) {
        m.remove("column");
    }
    // Keep multiline extents and declaration extents for navigation.
    if !m.contains_key("symbol") && m.get("endLine") == m.get("line") {
        m.remove("endLine");
        m.remove("endColumn");
    }
    Value::Object(m)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn envelope() -> Value {
        json!({"success":true,"error":null,"meta":{"durationMs":2,"partial":false,"degraded":null,"indexRevision":9,"generation":1},
            "data":{"query":"fn","scope":{"root":"/repo"},"route":{"target":"content","match":"literal","tier":"lexical"},"exhaustive":true,
                "coverage":{"complete":true,"scannedFiles":1,"inScopeFiles":1,"stoppedAt":null,"resumedFrom":null},
                "matches":[{"path":"src/cache.rs","line":42,"column":1,"endLine":42,"endColumn":3,"language":"rust","matchSpans":[[0,2]],"preview":"fn invalidate_cache() {"}],
                "paging":{"skip":0,"returned":1,"hasMore":false},"hints":[],"continuationToken":null}})
    }
    fn compact(v: Value) -> Value {
        let args = json!({"target":"content","match":"literal"})
            .as_object()
            .cloned();
        serde_json::from_str(&render("find", &args, Detail::Compact, v.to_string())).unwrap()
    }
    #[test]
    fn ordinary_search_has_only_the_requested_small_shape() {
        let result = compact(envelope());
        assert_eq!(
            result,
            json!({"root":"/repo","complete":true,"matches":[{"path":"src/cache.rs","line":42,"text":"fn invalidate_cache() {"}]})
        );
        assert!(result.to_string().len() < 150);
    }
    #[test]
    fn compact_keeps_scope_advice_separate_from_query_advice() {
        for mode in ["literal", "regex", "word"] {
            let mut v = envelope();
            v["data"]["matches"] = json!([]);
            v["data"]["route"]["match"] = json!(mode);
            let scope_hint = "This search excludes ignored files, including linked worktrees under ignored paths. Use load only if you intended another checkout.";
            v["data"]["hints"] = json!(["no strict matches; a fuzzy retry may help", scope_hint]);
            let c = compact(v);
            assert!(c["hints"].as_array().unwrap().contains(&json!(scope_hint)));
            assert_eq!(c["root"], "/repo");
            assert_eq!(
                c["hints"].as_array().unwrap().len(),
                if mode == "word" { 2 } else { 1 }
            );
        }
    }

    #[test]
    fn an_empty_scope_keeps_its_zero_file_count() {
        let mut v = envelope();
        v["data"]["matches"] = json!([]);
        v["data"]["coverage"]["scannedFiles"] = json!(0);
        v["data"]["coverage"]["inScopeFiles"] = json!(0);
        let c = compact(v);
        assert_eq!(c["coverage"], json!({"scannedFiles":0,"inScopeFiles":0}));
        assert_eq!(c["complete"], true);
    }

    #[test]
    fn full_and_failure_are_unchanged() {
        let full = envelope().to_string();
        assert_eq!(render("find", &None, Detail::Full, full.clone()), full);
        let failure =
            json!({"success":false,"error":"call load(root)","data":null,"meta":{}}).to_string();
        assert_eq!(
            render("find", &None, Detail::Compact, failure.clone()),
            failure
        );
    }
    #[test]
    fn paging_does_not_change_scan_completeness() {
        let mut v = envelope();
        v["data"]["paging"]["hasMore"] = json!(true);
        assert_eq!(compact(v.clone())["next"], json!({"skip":1}));
        assert_eq!(compact(v.clone())["complete"], true);
        v["data"]["paging"]["returned"] = json!(0);
        assert!(compact(v).get("next").is_none());
    }
    #[test]
    fn offset_pages_keep_identity_through_the_last_page() {
        let mut v = envelope();
        v["data"]["paging"]["hasMore"] = json!(true);
        v["meta"]["pageIdentity"] = json!("session:1:9:3:4");
        let first = compact(v.clone());
        assert_eq!(first["pageIdentity"], "session:1:9:3:4");
        v["data"]["paging"]["hasMore"] = json!(false);
        v["data"]["paging"]["skip"] = json!(1);
        v["meta"]["pageIdentity"] = json!("session:1:9:4:5");
        assert_eq!(compact(v)["pageIdentity"], "session:1:9:4:5");
    }

    #[test]
    fn fuzzy_continuation_replacement_clears_the_previous_offset() {
        let mut v = envelope();
        v["data"]["continuationToken"] = json!("fuzzy:snapshot:2");
        let args = json!({"query":"needle", "target":"content", "match":"fuzzy", "skip":1})
            .as_object()
            .cloned();
        let c: Value =
            serde_json::from_str(&render("find", &args, Detail::Compact, v.to_string())).unwrap();
        assert_eq!(
            c["next"],
            json!({"continuationToken":"fuzzy:snapshot:2", "skip":0})
        );
    }

    #[test]
    fn partial_degraded_and_resumed_facts_survive() {
        let mut v = envelope();
        v["data"]["exhaustive"] = json!(false);
        v["meta"]["partial"] = json!(true);
        v["meta"]["degraded"] = json!("scan budget exhausted");
        v["data"]["coverage"] = json!({"complete":false,"scannedFiles":800,"inScopeFiles":1200,"stoppedAt":"z.rs","resumedFrom":"m.rs"});
        v["data"]["continuationToken"] = json!("token");
        let c = compact(v);
        assert_eq!(c["complete"], false);
        assert_eq!(c["reason"], "time_budget");
        assert_eq!(c["next"], json!({"continuationToken":"token"}));
        assert_eq!(c["coverage"]["scannedFiles"], 800);
        assert_eq!(c["coverage"]["resumedFrom"], "m.rs");
        assert_eq!(c["degraded"], "scan budget exhausted");
    }
    #[test]
    fn ranked_is_distinct_from_an_interrupted_scan() {
        let mut v = envelope();
        v["data"]["exhaustive"] = json!(false);
        v["data"]["coverage"] = Value::Null;
        v["data"]["route"]["match"] = json!("fuzzy");
        v["data"]["matches"] = json!([]);
        let c = compact(v);
        assert_eq!(c["reason"], "ranked");
        assert_eq!(c["matches"], json!([]));
        assert!(c.get("coverage").is_none());
    }
    #[test]
    fn incomplete_fuzzy_results_withhold_offsets_until_ready() {
        let mut v = envelope();
        v["data"]["exhaustive"] = json!(false);
        v["data"]["coverage"] = Value::Null;
        v["data"]["route"]["match"] = json!("fuzzy");
        v["data"]["paging"]["hasMore"] = json!(true);
        v["meta"]["partial"] = json!(true);
        let incomplete = compact(v.clone());
        assert!(incomplete.get("next").is_none());
        assert!(
            incomplete["hints"][0]
                .as_str()
                .unwrap()
                .contains("Retry without skip")
        );
        v["meta"]["partial"] = json!(false);
        assert_eq!(compact(v)["next"], json!({"skip":1}));
    }

    #[test]
    fn failed_semantic_query_reports_unavailable() {
        let mut v = envelope();
        v["data"]["exhaustive"] = json!(false);
        v["data"]["coverage"] = Value::Null;
        v["data"]["route"]["tier"] = json!("semantic");
        v["data"]["matches"] = json!([]);
        v["meta"]["partial"] = json!(true);
        let failed = compact(v.clone());
        assert_eq!(failed["reason"], "unavailable");
        assert!(failed.get("coverage").is_none());
        v["meta"]["partial"] = json!(false);
        assert_eq!(compact(v)["reason"], "ranked");
    }

    #[test]
    fn a_full_resumed_page_offers_requery_instead_of_invalid_skip() {
        let mut v = envelope();
        v["data"]["paging"]["hasMore"] = json!(true);
        v["data"]["coverage"]["resumedFrom"] = json!("m.rs");
        let args = json!({"target":"content","match":"literal","continuationToken":"token"})
            .as_object()
            .cloned();
        let c: Value =
            serde_json::from_str(&render("find", &args, Detail::Compact, v.to_string())).unwrap();
        assert_eq!(c["resumedFrom"], "m.rs");
        assert!(c.get("next").is_none());
        assert!(c["hints"][0].as_str().unwrap().contains("larger take"));
    }

    #[test]
    fn semantic_progress_and_multiline_extents_survive() {
        let mut v = envelope();
        v["meta"]["semantic"] = json!({"state":"loading","ready":false});
        v["meta"]["degraded"] = json!("semantic unavailable; answered lexically");
        v["data"]["matches"][0]["endLine"] = json!(44);
        let c = compact(v);
        assert_eq!(c["semantic"]["ready"], false);
        assert_eq!(c["matches"][0]["endLine"], 44);
        assert_eq!(c["matches"][0]["endColumn"], 3);
        assert!(c["route"].is_object());
    }

    #[test]
    fn multi_root_stops_and_revision_vector_survive_compaction() {
        for (reason, expected, token) in [
            ("budget", "time_budget", true),
            ("parse_cap", "scan_limit", false),
        ] {
            let mut v = envelope();
            v["meta"]["partial"] = json!(true);
            v["meta"]["rootRevisions"] =
                json!([{"rootId":"one","indexRevision":10},{"rootId":"two","indexRevision":1}]);
            v["data"]["roots"] = json!([{"rootId":"one"},{"rootId":"two"}]);
            v["data"]["coverage"] = json!({"roots":[{"rootId":"one","complete":true},{"rootId":"two","complete":false,"reason":reason,"stoppedAt":"a.rs"}]});
            if token {
                v["data"]["continuationToken"] = json!("scan-token");
            }
            let c = compact(v.clone());
            assert_eq!(c["complete"], false);
            assert_eq!(c["reason"], expected);
            assert_eq!(c["rootRevisions"], v["meta"]["rootRevisions"]);
            if token {
                assert_eq!(c["next"]["continuationToken"], "scan-token");
            }
        }
    }
    #[test]
    fn detail_rejects_unknown_and_non_string_values() {
        for value in [json!("brief"), Value::Null, json!(false), json!(7)] {
            assert!(
                Detail::take(&mut json!({"responseDetail":value}).as_object().cloned()).is_err()
            );
        }
        assert!(matches!(Detail::take(&mut None), Ok(Detail::Compact)));
    }
}
