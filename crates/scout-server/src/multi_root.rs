//! Root-set tools. Collection precedes global paging and ranking.
use crate::envelope::{Meta, fail, ok};
use crate::router::{self, Effective};
use crate::tools::{self, FindControl, ScopeFilter};
use crate::workspace::{RootEntry, RootRequest, Workspace, WorkspaceSet};
use rmcp::model::JsonObject;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

fn parse(envelope: String) -> Value {
    serde_json::from_str(&envelope).expect("tool envelope")
}
fn args_value(args: &Option<JsonObject>, key: &str) -> Option<Value> {
    args.as_ref().and_then(|args| args.get(key)).cloned()
}
fn meta(set: &WorkspaceSet) -> Meta {
    selected_meta(set, &set.roots)
}
fn selected_meta(set: &WorkspaceSet, selected: &[RootEntry]) -> Meta {
    let revisions: Vec<_> = selected
        .iter()
        .map(|entry| (entry.id.as_str(), entry.state.gate.revision()))
        .collect();
    let mut meta = Meta::new(
        revisions
            .iter()
            .map(|(_, revision)| *revision)
            .max()
            .unwrap_or(0),
        set.generation,
    );
    if set.roots.len() > 1 {
        meta.root_revisions = Some(json!(
            revisions
                .into_iter()
                .map(|(id, revision)| { json!({"rootId":id,"indexRevision":revision}) })
                .collect::<Vec<_>>()
        ));
    }
    meta
}
fn semantic_source(workspace: &Workspace, entry: &RootEntry) -> &'static str {
    if entry.semantic_override.is_some() {
        "runtime"
    } else if workspace.startup_semantic_override().is_some() {
        "startup"
    } else if entry.state.semantic_config_explicit {
        "root-config"
    } else {
        "default"
    }
}
fn root_status(workspace: &Workspace, entry: &RootEntry) -> Value {
    let mut data = parse(tools::server_status(&entry.state))["data"].take();
    data["rootId"] = json!(entry.id);
    data["settings"] = json!({"semantic":{"enabled":entry.state.config.semantic.enabled,"source":semantic_source(workspace,entry),"runtimeOverride":entry.semantic_override},"configPath":entry.state.paths.config_path.to_string_lossy(),"load":format!("{:?}",entry.state.config.load).to_lowercase(),"limits":{"findBudgetMs":entry.state.config.limits.find_budget_ms,"syncBudgetMs":entry.state.config.limits.sync_budget_ms,"parseCap":entry.state.config.limits.structural_parse_cap,"takeMax":entry.state.config.limits.take_max},"ignore":entry.state.config.ignore,"semanticModel":entry.state.config.semantic.model});
    data
}
pub fn status(workspace: &Workspace) -> String {
    status_set(workspace, &workspace.snapshot())
}
fn status_set(workspace: &Workspace, set: &WorkspaceSet) -> String {
    let roots: Vec<_> = set
        .roots
        .iter()
        .map(|entry| {
            let mut data = root_status(workspace, entry);
            data["ownedFiles"] = json!(
                entry
                    .state
                    .engine
                    .files()
                    .iter()
                    .filter(|path| set.owns(entry, path))
                    .count()
            );
            data["excludedRootIds"] = json!(
                set.roots
                    .iter()
                    .filter(|other| other.id != entry.id
                        && other.state.paths.root.starts_with(&entry.state.paths.root))
                    .map(|other| &other.id)
                    .collect::<Vec<_>>()
            );
            data
        })
        .collect();
    let mut data = if roots.is_empty() {
        parse(tools::server_status_unloaded(workspace, set.generation))["data"].take()
    } else if roots.len() == 1 {
        roots[0].clone()
    } else {
        json!({"version":env!("CARGO_PKG_VERSION"),"loaded":true,"root":Value::Null,"license":crate::license::license_status(),"telemetry":{"enabled":workspace.telemetry().enabled()},"feedback":workspace.feedback().status_json()})
    };
    data["roots"] = json!(roots);
    data["generation"] = json!(set.generation);
    data["policy"] = if roots.is_empty() {
        Value::Null
    } else {
        set.policy_json()
    };
    if !roots.is_empty() {
        data["policy"]["fuzzyBudgetMs"] = json!(workspace.fuzzy_budget_ms());
    }
    data["resourceLimits"] = json!({"scoutManagedWorkers":workspace.pool.capacity(),"activeScoutWorkers":workspace.pool.active_workers(),"sharedWorkerPool":true,"initialScanAdmission":"serialized until backend completion","backendPools":{"fff":"Process-wide system-derived Rayon pools. The Scout worker setting does not limit them.","candleCpu":"CPU matrix operations can use system-derived Rayon or gemm threads outside Scout worker leases."},"maximumRoots":crate::workspace::MAX_ROOTS});
    ok(data, &meta(set))
}

pub fn load(workspace: &Workspace, args: Option<JsonObject>) -> String {
    let failure_meta = meta(&workspace.snapshot());
    let args = args.unwrap_or_default();
    let acknowledge = match args.get("acknowledge") {
        None => false,
        Some(Value::Bool(value)) => *value,
        _ => return fail("acknowledge must be a boolean.", &failure_meta),
    };
    let add = match args.get("mode").and_then(Value::as_str) {
        None if !args.contains_key("mode") => false,
        Some("replace") => false,
        Some("add") => true,
        _ => return fail("mode must be replace or add.", &failure_meta),
    };
    let semantic = |value: Option<&Value>| -> Result<Option<Option<bool>>, String> {
        match value {
            None => Ok(None),
            Some(Value::Null) => Ok(Some(None)),
            Some(Value::Bool(value)) => Ok(Some(Some(*value))),
            _ => Err("semantic must be a boolean or null.".into()),
        }
    };
    let requests: Result<Vec<RootRequest>, String> = match (args.get("root"), args.get("roots")) {
        (Some(Value::String(root)), None) if !root.trim().is_empty() => {
            semantic(args.get("semantic")).map(|semantic| {
                vec![RootRequest {
                    root: PathBuf::from(root),
                    semantic,
                }]
            })
        }
        (None, Some(Value::Array(roots))) if !args.contains_key("semantic") => roots
            .iter()
            .map(|root| {
                let object = root
                    .as_object()
                    .ok_or("Each roots entry must be an object.")?;
                if object.keys().any(|key| key != "root" && key != "semantic") {
                    return Err("A roots entry accepts only root and semantic.".into());
                }
                let root = object
                    .get("root")
                    .and_then(Value::as_str)
                    .filter(|root| !root.trim().is_empty())
                    .ok_or("Each roots entry requires a non-empty root path.")?;
                Ok(RootRequest {
                    root: PathBuf::from(root),
                    semantic: semantic(object.get("semantic"))?,
                })
            })
            .collect(),
        _ => Err(
            "Supply exactly one of root or roots. Top-level semantic is valid only with root."
                .into(),
        ),
    };
    let requests = match requests {
        Ok(requests) => requests,
        Err(error) => return fail(&error, &failure_meta),
    };
    match workspace.load_roots(requests, add, acknowledge) {
        Err(error) => fail(&error, &failure_meta),
        Ok(transition) => {
            let mut envelope = parse(status_set(workspace, &transition.set));
            envelope["data"]["transition"] = json!({"mode":if add{"add"}else{"replace"},"added":transition.added,"updated":transition.updated,"unchanged":transition.unchanged,"removed":transition.removed,"policyChanged":transition.policy_changed});
            envelope.to_string()
        }
    }
}
pub fn unload(workspace: &Workspace, args: Option<JsonObject>) -> String {
    let selector = args_value(&args, "rootIds");
    match workspace.unload_transition(selector.as_ref()) {
        Err(error) => fail(&error, &meta(&workspace.snapshot())),
        Ok((set, removed)) => {
            let mut envelope = parse(status_set(workspace, &set));
            envelope["data"]["removed"] = json!(removed);
            envelope.to_string()
        }
    }
}

fn scope_selector(args: &Option<JsonObject>) -> Option<Value> {
    args.as_ref()
        .and_then(|args| args.get("scope"))
        .and_then(|scope| scope.get("rootIds"))
        .cloned()
}
fn excluded(set: &WorkspaceSet, entry: &RootEntry) -> Vec<String> {
    set.roots
        .iter()
        .filter(|other| {
            other.id != entry.id && other.state.paths.root.starts_with(&entry.state.paths.root)
        })
        .filter_map(|other| {
            other
                .state
                .paths
                .root
                .strip_prefix(&entry.state.paths.root)
                .ok()
        })
        .map(|path| scout_core::paths::normalize_slashes(&path.to_string_lossy()))
        .collect()
}
fn query_key(
    workspace: &Workspace,
    set: &WorkspaceSet,
    selected: &[RootEntry],
    args: &Option<JsonObject>,
) -> String {
    let mut args = args.clone().unwrap_or_default();
    args.remove("skip");
    args.remove("take");
    args.remove("continuationToken");
    json!([
        workspace.session,
        set.generation,
        selected.iter().map(|entry| &entry.id).collect::<Vec<_>>(),
        args
    ])
    .to_string()
}
fn page(matches: &[Value], skip: usize, take: usize) -> Vec<Value> {
    matches.iter().skip(skip).take(take).cloned().collect()
}
fn ordered(a: &Value, b: &Value) -> std::cmp::Ordering {
    a["rootId"]
        .as_str()
        .cmp(&b["rootId"].as_str())
        .then_with(|| a["path"].as_str().cmp(&b["path"].as_str()))
        .then_with(|| a["line"].as_u64().cmp(&b["line"].as_u64()))
        .then_with(|| a["column"].as_u64().cmp(&b["column"].as_u64()))
}
#[allow(clippy::too_many_arguments)]
fn finish(
    set: &WorkspaceSet,
    query: &str,
    route: Value,
    matches: Vec<Value>,
    paging: Value,
    mut coverage: Vec<Value>,
    partial: bool,
    exhaustive: bool,
    hints: Vec<Value>,
    identity: Option<String>,
) -> Value {
    for item in &mut coverage {
        if let Some(entry) = set.roots.iter().find(|entry| item["rootId"] == entry.id) {
            item["excludedRootIds"] = json!(
                set.roots
                    .iter()
                    .filter(|other| other.id != entry.id
                        && other.state.paths.root.starts_with(&entry.state.paths.root))
                    .map(|other| &other.id)
                    .collect::<Vec<_>>()
            );
        }
    }
    let selected: Vec<_> = set
        .roots
        .iter()
        .filter(|entry| coverage.iter().any(|root| root["rootId"] == entry.id))
        .cloned()
        .collect();
    let mut combined_coverage = json!({"roots":coverage});
    for field in ["scannedFiles", "inScopeFiles"] {
        let counts: Option<Vec<_>> = coverage.iter().map(|root| root[field].as_u64()).collect();
        if let Some(counts) = counts {
            combined_coverage[field] = json!(counts.into_iter().sum::<u64>());
        }
    }
    let mut envelope = parse(ok(
        json!({"query":query,"scope":{"root":Value::Null},"roots":set.root_table(),"route":route,"exhaustive":exhaustive,"matches":matches,"paging":paging,"coverage":combined_coverage,"hints":hints,"continuationToken":Value::Null}),
        &selected_meta(set, &selected),
    ));
    envelope["meta"]["partial"] = json!(partial);
    envelope["meta"]["pageIdentity"] = json!(identity);
    envelope
}

#[derive(Clone)]
struct Resume {
    key: String,
    root_id: String,
    at: String,
    membership: String,
    prefixes: Vec<(String, Vec<[u8; 16]>)>,
}
fn digest(value: impl AsRef<[u8]>) -> String {
    hex::encode(Sha256::digest(value.as_ref()))
}
fn members(
    set: &WorkspaceSet,
    selected: &[RootEntry],
    scope: &ScopeFilter,
) -> Vec<(String, String)> {
    selected
        .iter()
        .flat_map(|entry| {
            entry
                .state
                .engine
                .files()
                .iter()
                .filter(|path| set.owns(entry, path) && scope.keeps(path))
                .map(|path| (entry.id.clone(), path.clone()))
                .collect::<Vec<_>>()
        })
        .collect()
}
struct SavedResume {
    id: String,
    created: Instant,
    resume: Resume,
    bytes: usize,
}
#[derive(Default)]
pub(crate) struct ScanCache(Mutex<VecDeque<SavedResume>>);
impl ScanCache {
    fn capture(&self, resume: Resume) -> Option<String> {
        let bytes = resume
            .prefixes
            .iter()
            .map(|(_, digests)| digests.len() * 16)
            .sum::<usize>()
            + resume.key.len()
            + resume.membership.len();
        if bytes > 32 * 1024 * 1024 {
            return None;
        }
        let mut cache = self.0.lock().unwrap_or_else(|error| error.into_inner());
        let now = Instant::now();
        cache.retain(|saved| now.duration_since(saved.created) < Duration::from_secs(120));
        while cache.len() >= 32
            || cache.iter().map(|saved| saved.bytes).sum::<usize>() + bytes > 32 * 1024 * 1024
        {
            cache.pop_front();
        }
        let id = uuid::Uuid::new_v4().to_string();
        cache.push_back(SavedResume {
            id: id.clone(),
            created: now,
            resume,
            bytes,
        });
        Some(format!("multi:{id}"))
    }
    fn resume(&self, token: &str) -> Option<Resume> {
        let id = token.strip_prefix("multi:")?;
        let mut cache = self.0.lock().unwrap_or_else(|error| error.into_inner());
        let now = Instant::now();
        cache.retain(|saved| now.duration_since(saved.created) < Duration::from_secs(120));
        cache
            .iter()
            .find(|saved| saved.id == id)
            .map(|saved| saved.resume.clone())
    }
}
fn prefix_matches(
    selected: &[RootEntry],
    members: &[(String, String)],
    resume: &Resume,
    paths_only: bool,
    deadline: Option<Instant>,
) -> Result<bool, String> {
    for (id, expected) in &resume.prefixes {
        let mut actual = scout_core::scan::ScanFingerprint::default();
        let entry = selected
            .iter()
            .find(|entry| entry.id == *id)
            .ok_or("The earlier root is unavailable.")?;
        for (_, path) in members.iter().filter(|(member_id, path)| {
            member_id == id
                && (id.as_str(), path.as_str()) < (resume.root_id.as_str(), resume.at.as_str())
        }) {
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                return Err(
                    "The earlier prefix cannot be verified within the operation deadline.".into(),
                );
            }
            actual.push(if paths_only {
                scout_core::scan::path_fingerprint(path)
            } else {
                scout_core::scan::file_fingerprint(
                    path,
                    &scout_core::scan::read_scannable(&entry.state.paths.root.join(path)),
                )
            });
        }
        if actual.finish()
            != scout_core::scan::ScanFingerprint::from_digests(expected.clone()).finish()
        {
            return Ok(false);
        }
    }
    Ok(true)
}

pub fn find(workspace: &Workspace, args: Option<JsonObject>) -> String {
    let started = Instant::now();
    let mut envelope = parse(find_inner(workspace, args.clone(), started));
    envelope["meta"]["durationMs"] = json!(started.elapsed().as_millis() as u64);
    if envelope["success"] == true
        && envelope["data"]["roots"].is_array()
        && let Ok(params) = tools::parse_find_params(&args)
    {
        let route = &envelope["data"]["route"];
        workspace
            .telemetry()
            .record_find_route(crate::telemetry::FindRoute {
                target: &params.target,
                resolved_target: route["target"].as_str().unwrap_or("content"),
                match_mode: router::resolve(&params, false)
                    .requested_match
                    .unwrap_or("auto"),
                resolved_match: route["match"].as_str().unwrap_or("fuzzy"),
                tier: route["tier"].as_str().unwrap_or("lexical"),
                degraded: !envelope["meta"]["degraded"].is_null(),
                exhaustive: envelope["data"]["exhaustive"] == true,
                partial: envelope["meta"]["partial"] == true,
                has_matches: envelope["data"]["matches"]
                    .as_array()
                    .is_some_and(|matches| !matches.is_empty()),
                duration: started.elapsed(),
            });
    }
    envelope.to_string()
}
fn find_inner(workspace: &Workspace, args: Option<JsonObject>, started: Instant) -> String {
    let early_params = match tools::parse_find_params(&args) {
        Ok(params) => params,
        Err(error) => return fail(&error, &meta(&workspace.snapshot())),
    };
    let early_plan = router::resolve(&early_params, false);
    let admission_budget = if matches!(
        early_plan.effective,
        Effective::FuzzyFiles
            | Effective::FuzzyContent
            | Effective::FuzzyIdentifiers
            | Effective::Semantic
    ) {
        workspace.fuzzy_budget_ms()
    } else {
        workspace.admission_find_budget_ms()
    };
    let set = match workspace.snapshot_deadline(crate::cli_limits::deadline(admission_budget)) {
        Ok(set) => set,
        Err(error) => return fail(&error, &Meta::new(0, 0)),
    };
    if set.roots.is_empty() {
        return tools::unloaded("find", set.generation);
    }
    let selector = scope_selector(&args);
    let selected = match set.selected(selector.as_ref()) {
        Ok(selected) => selected,
        Err(error) => return fail(&error, &meta(&set)),
    };
    let params = match tools::parse_find_params(&args) {
        Ok(params) => params,
        Err(error) => return fail(&error, &meta(&set)),
    };
    if set.roots.len() == 1 {
        return tools::find_at_generation(&selected[0].state, args, set.generation);
    }
    let key = query_key(workspace, &set, &selected, &args);
    let take = params.take.min(set.policy.limits.take_max);
    let skip = params.skip;
    if take == 0 {
        return fail("limits.take-max must be positive.", &meta(&set));
    }
    if let Some(token) = params
        .continuation_token
        .as_deref()
        .filter(|token| crate::fuzzy_snapshot::is_token(token))
    {
        if skip != 0 {
            return fail(
                "continuationToken cannot be combined with skip.",
                &meta(&set),
            );
        }
        return match workspace.fuzzy_snapshots.resume(token, &key, take) {
            Ok(page) => page.to_string(),
            Err(error) => fail(error, &meta(&set)),
        };
    }
    if let Some(token) = params.continuation_token.as_deref() {
        if skip != 0 {
            return fail(
                "continuationToken cannot be combined with skip.",
                &meta(&set),
            );
        }
        let route = router::resolve(&params, false);
        if !matches!(
            route.effective,
            Effective::StrictContent(_) | Effective::StrictPaths(_)
        ) || workspace
            .scan_cache
            .resume(token)
            .is_none_or(|resume| resume.key != key)
        {
            return fail(
                "The continuation token is invalid for this query or route. Restart without continuationToken.",
                &meta(&set),
            );
        }
    }
    let scope = match ScopeFilter::build(&params) {
        Ok(scope) => scope,
        Err(error) => return fail(&error, &meta(&set)),
    };
    let initial_plan = router::resolve(&params, false);
    let initially_ranked = matches!(
        initial_plan.effective,
        Effective::FuzzyFiles | Effective::FuzzyContent | Effective::FuzzyIdentifiers
    ) || params.target == "semantic";
    let initial_budget = if initially_ranked {
        workspace.fuzzy_budget_ms()
    } else {
        set.policy.limits.find_budget_ms
    };
    let initial_deadline = if initial_budget == 0 {
        None
    } else {
        started.checked_add(Duration::from_millis(initial_budget))
    };
    for entry in &selected {
        if let Err(error) = entry.state.engine.files_deadline(initial_deadline) {
            return fail(&error, &meta(&set));
        }
    }
    let enabled: Vec<_> = selected
        .iter()
        .filter(|entry| entry.state.config.semantic.enabled)
        .cloned()
        .collect();
    let disabled: Vec<_> = selected
        .iter()
        .filter(|entry| !entry.state.config.semantic.enabled)
        .map(|entry| entry.id.clone())
        .collect();
    let explicit_semantic = params.target == "semantic";
    let semantic_plan = router::resolve(&params, true);
    let wants_semantic = matches!(semantic_plan.effective, Effective::Semantic);
    if wants_semantic {
        for entry in &enabled {
            if matches!(
                entry.state.semantic.status(),
                crate::state::SemanticStatus::Idle
            ) {
                entry.state.semantic.request_rewarm();
            } else {
                entry.state.semantic.mark_queried();
            }
        }
    }
    let semantic_ready = !enabled.is_empty()
        && enabled
            .iter()
            .all(|entry| entry.state.semantic.ready().is_some())
        && compatible(&enabled);
    let serve_semantic =
        wants_semantic && semantic_ready && (explicit_semantic || disabled.is_empty());
    let mut plan = router::resolve(&params, false);
    if matches!(plan.effective, Effective::SymbolOutline)
        && !selected.iter().any(|entry| {
            entry.state.engine.files().iter().any(|path| {
                set.owns(entry, path)
                    && scope.keeps(path)
                    && scout_lexical::language::language_of(path)
                        .and_then(scout_structural::grammar_for)
                        .is_some()
            })
        })
    {
        plan.effective = Effective::FuzzyIdentifiers;
        plan.route_match = "fuzzy";
        plan.degraded = Some(
            "No selected files have a supported grammar. The result uses fuzzy identifiers.".into(),
        );
    }
    let mixed_symbols = matches!(plan.effective, Effective::SymbolOutline)
        && selected
            .iter()
            .any(|entry| !has_grammar(&set, entry, &scope));
    let ranked = matches!(
        plan.effective,
        Effective::FuzzyFiles | Effective::FuzzyContent | Effective::FuzzyIdentifiers
    ) || serve_semantic
        || mixed_symbols;
    let budget = if ranked {
        workspace.fuzzy_budget_ms()
    } else {
        set.policy.limits.find_budget_ms
    };
    let deadline = if budget == 0 {
        None
    } else {
        started.checked_add(Duration::from_millis(budget))
    };
    if serve_semantic
        && let Ok((matches, identity, capped)) = semantic(&set, &enabled, &scope, &params, deadline)
    {
        let window = page(&matches, skip, take);
        let tier = if window.iter().any(|item| item["lexical"] == true) {
            "hybrid"
        } else {
            "semantic"
        };
        let coverage=selected.iter().map(|entry|json!({"rootId":entry.id,"complete":false,"reason":if entry.state.config.semantic.enabled{"ranked"}else{"semantic_disabled"},"searched":entry.state.config.semantic.enabled,"semantic":crate::state::semantic_meta(&entry.state.semantic.status(),entry.state.semantic.get().map(|engine|engine.progress()))})).collect();
        let mut envelope = finish(
            &set,
            &params.query,
            json!({"target":"semantic","match":"fuzzy","tier":tier}),
            window,
            crate::paging::paging_json(
                skip,
                take,
                matches.len(),
                capped,
                take.min(matches.len().saturating_sub(skip)),
            ),
            coverage,
            false,
            false,
            Vec::new(),
            Some(digest(json!([key, identity]).to_string())),
        );
        semantic_selection(&mut envelope, &selected, &enabled, &disabled, &enabled);
        return envelope.to_string();
    }
    if mixed_symbols {
        return mixed_symbol_snapshot(
            workspace, &set, &selected, &scope, &params, &plan, &args, key, deadline,
        )
        .to_string();
    }
    // Query embedding or readiness failure requires whole-query fallback.
    if ranked {
        let (matches, partial, capped, coverage) = fuzzy(
            &set,
            &selected,
            &scope,
            &params,
            &plan,
            deadline,
            set.policy.limits.fuzzy_pool.saturating_mul(10),
        );
        let window = page(&matches, skip, take);
        let returned = window.len();
        let hints = fuzzy_budget_hints(&coverage);
        let mut envelope = finish(
            &set,
            &params.query,
            json!({"target":plan.route_target,"match":plan.route_match,"tier":"lexical"}),
            window,
            crate::paging::paging_json(skip, take, matches.len(), capped, returned),
            coverage,
            partial,
            false,
            hints,
            None,
        );
        if let Some(degraded) = &plan.degraded {
            envelope["meta"]["degraded"] = json!(degraded);
        }
        if wants_semantic {
            envelope["meta"]["degraded"] = json!(
                "Semantic roots are disabled, unavailable, warming, or incompatible. The whole selected set was searched lexically."
            );
            semantic_selection(&mut envelope, &selected, &enabled, &disabled, &selected);
        }
        return workspace
            .fuzzy_snapshots
            .capture(key, envelope, matches, skip, take)
            .to_string();
    }
    strict(
        workspace, &set, &selected, &scope, &params, args, &key, deadline,
    )
}
fn has_grammar(set: &WorkspaceSet, entry: &RootEntry, scope: &ScopeFilter) -> bool {
    entry.state.engine.files().iter().any(|path| {
        set.owns(entry, path)
            && scope.keeps(path)
            && scout_lexical::language::language_of(path)
                .and_then(scout_structural::grammar_for)
                .is_some()
    })
}

#[allow(clippy::too_many_arguments)]
fn mixed_symbol_snapshot(
    workspace: &Workspace,
    set: &WorkspaceSet,
    selected: &[RootEntry],
    scope: &ScopeFilter,
    params: &router::FindParams,
    plan: &router::Plan,
    args: &Option<JsonObject>,
    key: String,
    deadline: Option<Instant>,
) -> Value {
    let (native, fallback): (Vec<_>, Vec<_>) = selected
        .iter()
        .cloned()
        .partition(|entry| has_grammar(set, entry, scope));
    let cap = set.policy.limits.fuzzy_pool.saturating_mul(10);
    // Reserve a finite horizon for each route. Native declaration order and
    // fuzzy relevance have different meanings and never share numeric scores.
    let native_cap = cap / 2;
    let mut parse_left = set.policy.limits.structural_parse_cap;
    let mut matches = Vec::new();
    let mut coverage = Vec::new();
    let mut partial = false;
    let mut capped = false;
    for entry in &native {
        let remaining = native_cap.saturating_sub(matches.len());
        let mut root_args = args.clone().unwrap_or_default();
        root_args.remove("continuationToken");
        root_args.insert(
            "skip".into(),
            json!(if remaining == 0 { usize::MAX } else { 0 }),
        );
        root_args.insert("take".into(), json!(remaining.max(1)));
        let control = FindControl {
            policy: &set.policy,
            generation: set.generation,
            deadline,
            excluded_prefixes: excluded(set, entry),
            parse_cap: parse_left,
            candidate_cap: 0,
            start_at: None,
        };
        let output = parse(tools::find_controlled(
            &entry.state,
            Some(root_args),
            Some(&control),
        ));
        if output["success"] != true {
            partial = true;
            coverage.push(json!({"rootId":entry.id,"complete":false,"reason":"error","error":output["error"]}));
            continue;
        }
        let data = &output["data"];
        partial |= output["meta"]["partial"] == true;
        let returned = data["matches"].as_array().map_or(0, Vec::len);
        capped |= data["paging"]["total"].as_u64().unwrap_or(0) as usize > returned;
        let mut root_coverage = data["coverage"].clone();
        root_coverage["rootId"] = json!(entry.id);
        root_coverage["route"] = data["route"].clone();
        root_coverage["degraded"] = output["meta"]["degraded"].clone();
        root_coverage["semantic"] = crate::state::semantic_meta(
            &entry.state.semantic.status(),
            entry.state.semantic.get().map(|engine| engine.progress()),
        );
        parse_left =
            parse_left.saturating_sub(root_coverage["scannedFiles"].as_u64().unwrap_or(0) as usize);
        coverage.push(root_coverage);
        for mut item in data["matches"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .take(remaining)
        {
            item["rootId"] = json!(entry.id);
            matches.push(item);
        }
    }
    matches.sort_by(ordered);
    let mut fuzzy_plan = router::resolve(params, false);
    fuzzy_plan.effective = Effective::FuzzyIdentifiers;
    fuzzy_plan.route_match = "fuzzy";
    let (ranked, fuzzy_partial, fuzzy_capped, fuzzy_coverage) = fuzzy(
        set,
        &fallback,
        scope,
        params,
        &fuzzy_plan,
        deadline,
        cap.saturating_sub(native_cap),
    );
    partial |= fuzzy_partial;
    capped |= fuzzy_capped;
    matches.extend(ranked);
    coverage.extend(fuzzy_coverage);
    coverage.sort_by(|a, b| a["rootId"].as_str().cmp(&b["rootId"].as_str()));
    let take = params.take.min(set.policy.limits.take_max);
    let window = page(&matches, params.skip, take);
    let returned = window.len();
    let mut hints = fuzzy_budget_hints(&coverage);
    hints.push(json!("Native declarations precede fuzzy fallback candidates. Each route receives half the global candidate horizon. Native order uses root and path; fuzzy order uses relevance scores. For exhaustive occurrences, use target: content and match: word."));
    let mut envelope = finish(
        set,
        &params.query,
        json!({"target":plan.route_target,"match":"mixed","tier":"mixed"}),
        window,
        crate::paging::paging_json(params.skip, take, matches.len(), capped, returned),
        coverage,
        partial,
        false,
        hints,
        None,
    );
    envelope["meta"]["degraded"] = json!(
        "Some selected roots lack a symbol grammar. Their candidates use fuzzy identifier fallback."
    );
    envelope["data"]["ranking"] = json!({"order":"native-declarations-then-fuzzy-relevance","nativeCandidateCap":native_cap,"fuzzyCandidateCap":cap.saturating_sub(native_cap)});
    workspace
        .fuzzy_snapshots
        .capture(key, envelope, matches, params.skip, take)
}

fn semantic_selection(
    envelope: &mut Value,
    requested: &[RootEntry],
    eligible: &[RootEntry],
    disabled: &[String],
    searched: &[RootEntry],
) {
    let ids = |entries: &[RootEntry]| {
        entries
            .iter()
            .map(|entry| entry.id.clone())
            .collect::<Vec<_>>()
    };
    envelope["data"]["semanticSelection"] = json!({"requestedRootIds":ids(requested),"eligibleRootIds":ids(eligible),"searchedRootIds":ids(searched),"disabledRootIds":disabled});
}
fn compatible(enabled: &[RootEntry]) -> bool {
    let spaces: HashSet<_> = enabled
        .iter()
        .filter_map(|entry| {
            entry
                .state
                .semantic
                .ready()
                .map(|engine| engine.vector_space().to_string())
        })
        .collect();
    spaces.len() == 1
}
fn fuzzy(
    set: &WorkspaceSet,
    selected: &[RootEntry],
    scope: &ScopeFilter,
    params: &router::FindParams,
    plan: &router::Plan,
    deadline: Option<Instant>,
    cap: usize,
) -> (Vec<Value>, bool, bool, Vec<Value>) {
    let identifiers = matches!(plan.effective, Effective::FuzzyIdentifiers);
    let files_only = matches!(plan.effective, Effective::FuzzyFiles);
    let mut lanes: Vec<(usize, bool, Option<usize>)> = selected
        .iter()
        .enumerate()
        .flat_map(|(index, _)| {
            let mut lanes = Vec::new();
            if files_only || identifiers {
                lanes.push((index, true, Some(0)));
            }
            if !files_only {
                lanes.push((index, false, Some(0)));
            }
            lanes
        })
        .collect();
    let mut admitted = 0;
    let mut raw_fetched = 0;
    // Filtered backend hits do not consume the ranking horizon. Bound discarded
    // work separately, including queries whose configured deadline is disabled.
    let raw_cap = cap.saturating_mul(64).max(4096);
    let mut partial = false;
    let mut capped = false;
    let mut matches = Vec::new();
    let mut counts = vec![0usize; selected.len()];
    let mut searched = vec![false; selected.len()];
    let mut failures = HashMap::new();
    for entry in selected {
        if let Err(error) = entry.state.flush_lexical_deadline(deadline) {
            partial = true;
            failures.insert(entry.id.clone(), error);
        }
    }
    let batch = 64.min((cap / lanes.len().max(1)).max(1));
    while lanes.iter().any(|(_, _, offset)| offset.is_some())
        && admitted < cap
        && raw_fetched < raw_cap
    {
        for (index, file_lane, offset) in &mut lanes {
            let entry = &selected[*index];
            if failures.contains_key(&entry.id) {
                *offset = None;
                continue;
            }
            let Some(current) = *offset else {
                continue;
            };
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                capped = true;
                break;
            }
            searched[*index] = true;
            let limit = batch.min(cap - admitted).min(raw_cap - raw_fetched);
            if limit == 0 {
                break;
            }
            let remaining = deadline.map_or(Duration::from_secs(5), |deadline| {
                deadline.saturating_duration_since(Instant::now())
            });
            let membership = entry.state.engine.files();
            let keeps = |path: &str| {
                set.owns(entry, path)
                    && scope.keeps(path)
                    && membership
                        .binary_search_by(|file| file.as_str().cmp(path))
                        .is_ok()
            };
            if *file_lane {
                let out = entry.state.engine.fuzzy_files_with_budget(
                    &plan.pattern,
                    current,
                    limit,
                    remaining,
                );
                partial |= out.index_partial;
                raw_fetched += out.hits.len().max(
                    out.next_offset
                        .unwrap_or(current)
                        .saturating_sub(current)
                        .min(limit),
                );
                let kept = out.hits.iter().filter(|hit| keeps(&hit.path)).count();
                admitted += kept;
                counts[*index] += kept;
                *offset = out.next_offset.filter(|next| *next > current);
                for hit in out.hits.into_iter().filter(|hit| keeps(&hit.path)) {
                    matches.push(json!({"rootId":entry.id,"path":format_result(entry,&hit.path,params.path_style_absolute),"preview":hit.path,"score":hit.score}));
                }
            } else {
                let out = entry.state.engine.fuzzy_content(
                    &plan.pattern,
                    current,
                    limit,
                    if deadline.is_none() {
                        0
                    } else {
                        remaining.as_millis().max(1) as u64
                    },
                );
                partial |= out.index_partial;
                raw_fetched += out.hits.len().max(
                    out.next_offset
                        .unwrap_or(current)
                        .saturating_sub(current)
                        .min(limit),
                );
                let kept = out.hits.iter().filter(|hit| keeps(&hit.path)).count();
                admitted += kept;
                counts[*index] += kept;
                *offset = out.next_offset.filter(|next| *next > current);
                for hit in out.hits.into_iter().filter(|hit| keeps(&hit.path)) {
                    matches.push(json!({"rootId":entry.id,"path":format_result(entry,&hit.path,params.path_style_absolute),"line":hit.line,"column":hit.column,"preview":hit.preview.chars().take(params.max_preview_chars.min(set.policy.limits.preview_max)).collect::<String>(),"score":hit.score,"matchSpans":hit.spans}));
                }
            }
            if admitted >= cap || raw_fetched >= raw_cap {
                break;
            }
        }
        if capped {
            break;
        }
    }
    let raw_capped = raw_fetched >= raw_cap && lanes.iter().any(|(_, _, offset)| offset.is_some());
    partial |= raw_capped;
    capped |= lanes.iter().any(|(_, _, offset)| offset.is_some());
    matches.sort_by(|a, b| {
        b["score"]
            .as_i64()
            .cmp(&a["score"].as_i64())
            .then_with(|| ordered(a, b))
    });
    let mut seen = HashSet::new();
    matches.retain(|item| {
        seen.insert((
            item["rootId"].clone(),
            item["path"].clone(),
            item["line"].clone(),
            item["column"].clone(),
        ))
    });
    let coverage=selected.iter().enumerate().map(|(index,entry)|json!({"rootId":entry.id,"route":{"target":plan.route_target,"match":plan.route_match,"tier":"lexical"},"complete":false,"reason":if failures.contains_key(&entry.id){"freshness"}else if !searched[index]{if admitted>=cap {"candidate_cap"} else if raw_capped {"backend_candidate_cap"} else {"time_budget"}}else if raw_capped {"backend_candidate_cap"}else{"ranked"},"candidates":counts[index],"searched":searched[index],"error":failures.get(&entry.id),"semantic":crate::state::semantic_meta(&entry.state.semantic.status(),entry.state.semantic.get().map(|engine|engine.progress()))})).collect();
    (matches, partial, capped, coverage)
}
fn fuzzy_budget_hints(coverage: &[Value]) -> Vec<Value> {
    if coverage
        .iter()
        .any(|root| root["reason"] == "backend_candidate_cap")
    {
        vec![json!(
            "The backend candidate limit stopped fuzzy search before all admitted candidates were ranked. Narrow the scope, or use literal, word, or regex search for exhaustive occurrences. Continuation pages cover only captured candidates."
        )]
    } else {
        Vec::new()
    }
}
fn format_result(entry: &RootEntry, path: &str, absolute: bool) -> String {
    scout_core::paths::format_path(
        &entry.state.paths.root,
        path,
        if absolute {
            scout_core::paths::PathStyle::Absolute
        } else {
            scout_core::paths::PathStyle::Relative
        },
    )
}
fn semantic(
    set: &WorkspaceSet,
    enabled: &[RootEntry],
    scope: &ScopeFilter,
    params: &router::FindParams,
    deadline: Option<Instant>,
) -> Result<(Vec<Value>, String, bool), String> {
    let mut snapshots = Vec::new();
    let mut stats = scout_retrieval::SparseQueryStats::default();
    for entry in enabled {
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Err("Semantic budget expired.".into());
        }
        entry.state.flush_lexical_deadline(deadline)?;
        // Full reconciliation checks cancellation between each bounded batch.
        if let Some(engine) = entry.state.semantic.ready() {
            engine.reconcile(
                entry.state.engine.files().as_slice(),
                &|| deadline.is_some_and(|deadline| Instant::now() >= deadline),
                scout_core::pool::Work::Interactive,
            );
        }
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Err("Semantic reconciliation stopped at the find deadline.".into());
        }
        let engine = entry
            .state
            .semantic
            .ready()
            .ok_or("Semantic readiness changed.")?;
        let snapshot = engine.query_snapshot_deadline(
            &params.query,
            |path| set.owns(entry, path) && scope.keeps(path),
            deadline,
        )?;
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Err("Semantic ranking stopped at the find deadline.".into());
        }
        stats.extend(&snapshot.sparse_stats);
        snapshots.push((entry, snapshot));
    }
    if !compatible(enabled)
        || snapshots.iter().any(|(entry, snapshot)| {
            entry
                .state
                .semantic
                .ready()
                .is_none_or(|engine| engine.instance_identity() != snapshot.engine_id)
        })
    {
        return Err("Semantic readiness changed. Restart the query.".into());
    }
    let _ranking_lease = enabled[0]
        .state
        .pool
        .lease_until(1, scout_core::pool::Work::Interactive, deadline, &|| false)
        .ok_or("The semantic ranking deadline expired while waiting for workers.")?;
    let cancel = || deadline.is_some_and(|deadline| Instant::now() >= deadline);
    let check = || scout_retrieval::check_cancelled(&cancel).map_err(|error| error.to_string());
    let mut dense = Vec::new();
    let mut sparse = Vec::new();
    let mut payloads = BTreeMap::new();
    for (entry, snapshot) in &snapshots {
        for (id, score, payload) in &snapshot.dense {
            check()?;
            let key = (entry.id.clone(), id.clone());
            dense.push((key.clone(), *score));
            payloads.insert(key, (entry, payload.clone()));
        }
        for record in snapshot
            .sparse
            .iter()
            .filter(|_| snapshots.iter().all(|(_, snapshot)| snapshot.sparse_ready))
        {
            check()?;
            sparse.push(((entry.id.clone(), record.id.clone()), record.score(&stats)));
        }
    }
    scout_retrieval::sort_by_cancelled(
        &mut dense,
        |a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)),
        &cancel,
    )
    .map_err(|error| error.to_string())?;
    scout_retrieval::sort_by_cancelled(
        &mut sparse,
        |a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)),
        &cancel,
    )
    .map_err(|error| error.to_string())?;
    let mut fused: BTreeMap<(String, String), (f32, bool)> = BTreeMap::new();
    for (rank, (key, _)) in dense.into_iter().enumerate() {
        check()?;
        fused.entry(key).or_default().0 += 1.0 / (60.0 + rank as f32);
    }
    for (rank, (key, _)) in sparse.into_iter().enumerate() {
        check()?;
        let value = fused.entry(key).or_default();
        value.0 += 1.0 / (60.0 + rank as f32);
        value.1 = true;
    }
    let mut ranked = Vec::new();
    for item in fused {
        check()?;
        ranked.push(item);
    }
    scout_retrieval::sort_by_cancelled(
        &mut ranked,
        |a, b| b.1.0.total_cmp(&a.1.0).then(a.0.cmp(&b.0)),
        &cancel,
    )
    .map_err(|error| error.to_string())?;
    let cap = set.policy.limits.fuzzy_pool.saturating_mul(10).max(1);
    let mut path_counts = HashMap::new();
    let mut matches = Vec::new();
    for (key, (score, lexical)) in ranked {
        check()?;
        let Some((entry, payload)) = payloads.get(&key) else {
            continue;
        };
        let count = path_counts
            .entry((entry.id.clone(), payload.path.clone()))
            .or_insert(0);
        if *count >= 2 {
            continue;
        }
        *count += 1;
        matches.push(json!({"rootId":entry.id,"path":format_result(entry,&payload.path,params.path_style_absolute),"line":payload.start_line,"endLine":payload.end_line,"preview":payload.preview.chars().take(params.max_preview_chars.min(set.policy.limits.preview_max)).collect::<String>(),"score":score,"lexical":lexical}));
    }
    let capped = matches.len() > cap;
    matches.truncate(cap);
    let identity = digest(
        json!(
            snapshots
                .iter()
                .map(|(entry, snapshot)| json!([entry.id, snapshot.owned_identity]))
                .collect::<Vec<_>>()
        )
        .to_string(),
    );
    if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
        return Err("Semantic ranking stopped at the find deadline.".into());
    }
    Ok((matches, identity, capped))
}

#[allow(clippy::too_many_arguments)]
fn strict(
    workspace: &Workspace,
    set: &WorkspaceSet,
    selected: &[RootEntry],
    scope: &ScopeFilter,
    params: &router::FindParams,
    args: Option<JsonObject>,
    key: &str,
    deadline: Option<Instant>,
) -> String {
    let freshness: HashMap<_, _> = selected
        .iter()
        .map(|entry| {
            (
                entry.id.clone(),
                entry.state.flush_lexical_deadline(deadline),
            )
        })
        .collect();
    let full_members = members(set, selected, scope);
    let membership = digest(json!(full_members).to_string());
    let resume: Option<Resume> = match params.continuation_token.as_deref() {
        None => None,
        Some(_) if params.skip != 0 => {
            return fail(
                "continuationToken cannot be combined with skip.",
                &meta(set),
            );
        }
        Some(token) => match workspace.scan_cache.resume(token) {
            Some(resume) => Some(resume),
            None => {
                return fail(
                    "The continuation token is invalid. Restart without continuationToken.",
                    &meta(set),
                );
            }
        },
    };
    let paths_only = matches!(
        router::resolve(params, false).effective,
        Effective::StrictPaths(_)
    );
    if let Some(resume) = &resume {
        if resume.key != key
            || resume.membership != membership
            || !full_members
                .iter()
                .any(|(id, path)| id == &resume.root_id && path == &resume.at)
        {
            return fail(
                "The workspace, query, or scope changed. Restart without continuationToken.",
                &meta(set),
            );
        }
        match prefix_matches(selected, &full_members, resume, paths_only, deadline) {
            Ok(true) => {}
            _ => {
                return fail(
                    "Files in the earlier scan prefix changed or cannot be verified. Restart without continuationToken.",
                    &meta(set),
                );
            }
        }
    }
    let take = params.take.min(set.policy.limits.take_max);
    let mut remaining_skip = params.skip;
    let mut matches = Vec::new();
    let mut total = 0usize;
    let mut coverage = Vec::new();
    let mut partial = false;
    let mut exhaustive = true;
    let mut parse_left = set.policy.limits.structural_parse_cap;
    let mut candidate_left = set.policy.limits.fuzzy_pool.saturating_mul(10);
    let mut hints = Vec::new();
    let mut identities = Vec::new();
    let plan = router::resolve(params, false);
    let mut route =
        json!({"target":plan.route_target,"match":plan.route_match,"tier":plan.route_tier});
    let mut cursor = None;
    let mut lost = false;
    let mut prefixes = resume
        .as_ref()
        .map_or_else(Vec::new, |resume| resume.prefixes.clone());
    let scan_deadline = deadline.map(|deadline| {
        deadline
            .checked_sub(Duration::from_millis(
                set.policy.limits.find_budget_ms.div_ceil(4).min(500),
            ))
            .unwrap_or(deadline)
    });
    for entry in selected {
        let relevant: Vec<_> = full_members
            .iter()
            .filter(|(id, _)| id == &entry.id)
            .map(|(_, path)| path)
            .collect();
        if let Some(Err(error)) = freshness.get(&entry.id) {
            partial = true;
            exhaustive = false;
            lost = true;
            coverage.push(json!({"rootId":entry.id,"scannedFiles":0,"inScopeFiles":full_members.iter().filter(|(id,_)|id==&entry.id).count(),"complete":false,"reason":"freshness","error":error}));
            continue;
        }
        if resume
            .as_ref()
            .is_some_and(|resume| entry.id < resume.root_id)
        {
            coverage.push(json!({"rootId":entry.id,"scannedFiles":0,"inScopeFiles":0,"complete":true,"reason":"previous_leg"}));
            continue;
        }
        let start = resume
            .as_ref()
            .filter(|resume| resume.root_id == entry.id)
            .map(|resume| resume.at.clone());
        let in_scope = relevant
            .iter()
            .filter(|path| start.as_ref().is_none_or(|at| path.as_str() >= at.as_str()))
            .count();
        if cursor.is_some() || scan_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            partial |= in_scope > 0;
            exhaustive &= in_scope == 0;
            let first = relevant
                .iter()
                .find(|path| start.as_ref().is_none_or(|at| path.as_str() >= at.as_str()));
            if cursor.is_none()
                && parse_left > 0
                && let Some(first) = first
            {
                cursor = Some((entry.id.clone(), (*first).clone()));
            }
            coverage.push(json!({"rootId":entry.id,"scannedFiles":0,"inScopeFiles":in_scope,"complete":in_scope==0,"reason":if parse_left==0{"parse_cap"}else{"time_budget"},"stoppedAt":first}));
            continue;
        }
        let mut root_args = args.clone().unwrap_or_default();
        root_args.remove("continuationToken");
        root_args.insert(
            "skip".into(),
            json!(if matches.len() >= take {
                usize::MAX
            } else {
                remaining_skip
            }),
        );
        root_args.insert(
            "take".into(),
            json!(take.saturating_sub(matches.len()).max(1)),
        );
        let control = FindControl {
            policy: &set.policy,
            generation: set.generation,
            deadline: scan_deadline,
            excluded_prefixes: excluded(set, entry),
            parse_cap: parse_left,
            candidate_cap: candidate_left,
            start_at: start,
        };
        let envelope = parse(tools::find_controlled(
            &entry.state,
            Some(root_args),
            Some(&control),
        ));
        if envelope["success"] != true {
            partial = true;
            exhaustive = false;
            lost = true;
            coverage.push(json!({"rootId":entry.id,"scannedFiles":0,"inScopeFiles":in_scope,"complete":false,"reason":"error","error":envelope["error"]}));
            continue;
        }
        let data = &envelope["data"];
        if data["route"]["tier"] == "lexical" {
            // A degraded ranked root receives only the remaining global horizon.
            // Its backend can inspect filtered-out candidates, so reserve the
            // complete supplied horizon rather than counting returned hits.
            candidate_left = 0;
        }
        let digests: Vec<[u8; 16]> =
            serde_json::from_value(data["collector"]["scanDigests"].clone()).unwrap_or_default();
        if let Some((_, existing)) = prefixes.iter_mut().find(|(id, _)| id == &entry.id) {
            existing.extend(digests);
        } else {
            prefixes.push((entry.id.clone(), digests));
        }
        let root_total = data["paging"]["total"].as_u64().unwrap_or(0) as usize;
        total += root_total;
        remaining_skip = remaining_skip.saturating_sub(root_total);
        for item in data["matches"]
            .as_array()
            .into_iter()
            .flatten()
            .take(take.saturating_sub(matches.len()))
        {
            let mut item = item.clone();
            item["rootId"] = json!(entry.id);
            matches.push(item);
        }
        partial |= envelope["meta"]["partial"] == true;
        exhaustive &= data["exhaustive"] == true;
        lost |= data["collector"]["lostCoverage"] == true;
        if matches!(
            data["route"]["tier"].as_str(),
            Some("structural" | "treesitter")
        ) {
            parse_left = parse_left
                .saturating_sub(data["coverage"]["scannedFiles"].as_u64().unwrap_or(0) as usize);
        }
        let mut root_coverage = data["coverage"].clone();
        if !root_coverage.is_object() {
            root_coverage = json!({"scannedFiles":0,"inScopeFiles":in_scope,"complete":false,"reason":"ranked"});
        }
        root_coverage["rootId"] = json!(entry.id);
        root_coverage["route"] = data["route"].clone();
        root_coverage["semantic"] = json!({"enabled":entry.state.config.semantic.enabled,"state":entry.state.semantic.status().inline_state()});
        if root_coverage["complete"] != true {
            root_coverage["reason"] = data["collector"]["stopReason"].clone();
        }
        if data["collector"]["stopReason"] == "budget"
            && data["collector"]["resumable"] == true
            && let Some(at) = data["coverage"]["stoppedAt"].as_str()
        {
            cursor = Some((entry.id.clone(), at.to_string()));
        }
        identities.push(json!([
            entry.id,
            data["collector"]["contentIdentity"],
            data["route"],
            root_coverage["complete"]
        ]));
        hints.extend(
            data["hints"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|hint| {
                    !hint.as_str().is_some_and(|hint| {
                        hint.starts_with("NO RESUME") || hint.starts_with("Pass continuation")
                    })
                })
                .cloned(),
        );
        route = if route.is_null() {
            data["route"].clone()
        } else if route == data["route"] {
            route
        } else {
            json!({"target":params.target,"match":params.match_mode,"tier":"mixed"})
        };
        coverage.push(root_coverage);
    }
    let returned = matches.len();
    let identity =
        (!partial && exhaustive).then(|| digest(json!([key, membership, identities]).to_string()));
    let mut envelope = finish(
        set,
        &params.query,
        route,
        matches,
        crate::paging::paging_json(params.skip, take, total, partial || !exhaustive, returned),
        coverage,
        partial,
        exhaustive,
        hints,
        identity,
    );
    if let Some(resume) = &resume {
        match prefix_matches(selected, &full_members, resume, paths_only, deadline) {
            Ok(true) => {}
            _ => {
                return fail(
                    "The earlier scan prefix changed during this leg. Restart without continuationToken.",
                    &meta(set),
                );
            }
        }
        envelope["data"]["coverage"]["resumedFrom"] =
            json!({"rootId":resume.root_id,"path":resume.at});
    }
    if let Some((id, at)) = cursor
        && !lost
        && params.skip == 0
        && returned == total
        && full_members.iter().any(|(member_id, path)| {
            (member_id.as_str(), path.as_str()) < (id.as_str(), at.as_str())
        })
        && resume
            .as_ref()
            .is_none_or(|resume| resume.root_id != id || resume.at != at)
    {
        let resumable = matches!(
            router::resolve(params, false).effective,
            Effective::StrictContent(_) | Effective::StrictPaths(_)
        );
        if resumable {
            let token = Resume {
                key: key.to_string(),
                root_id: id,
                at,
                membership,
                prefixes,
            };
            if let Some(token) = workspace.scan_cache.capture(token) {
                envelope["data"]["continuationToken"] = json!(token);
            } else {
                envelope["data"]["hints"].as_array_mut().unwrap().push(json!("The scan token exceeds the cache limit. Narrow the scope and restart without continuationToken."));
            }
        }
    }
    envelope.to_string()
}

pub fn sync(workspace: &Workspace, args: Option<JsonObject>) -> String {
    let started = Instant::now();
    let initial = workspace.snapshot();
    if initial.roots.is_empty() {
        return tools::unloaded("sync", initial.generation);
    }
    let selector = args_value(&args, "rootIds");
    let full = match args_value(&args, "full") {
        None => false,
        Some(Value::Bool(full)) => full,
        _ => return fail("full must be a boolean.", &meta(&initial)),
    };
    let admission_deadline = if initial.policy.limits.sync_budget_ms != 0 {
        started.checked_add(Duration::from_millis(initial.policy.limits.sync_budget_ms))
    } else {
        None
    };
    let failure_meta = meta(&initial);
    let retained = if full {
        drop(initial);
        None
    } else {
        Some(initial)
    };
    #[cfg(test)]
    if full && let Some(hook) = workspace.sync_lifecycle_wait_hook.lock().unwrap().clone() {
        hook();
    }
    let guard = if full {
        loop {
            match workspace.build_lock.try_lock() {
                Ok(guard) => break Some(guard),
                Err(std::sync::TryLockError::Poisoned(error)) => break Some(error.into_inner()),
                Err(std::sync::TryLockError::WouldBlock) => {
                    if admission_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                        return fail(
                            "Full sync could not obtain the lifecycle owner before its deadline. Retry sync.",
                            &failure_meta,
                        );
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        }
    } else {
        None
    };
    let set = retained.unwrap_or_else(|| workspace.snapshot());
    let deadline = if set.roots.len() > 1 && set.policy.limits.sync_budget_ms != 0 {
        started.checked_add(Duration::from_millis(set.policy.limits.sync_budget_ms))
    } else {
        None
    };
    let selected = match set.selected(selector.as_ref()) {
        Ok(selected) => selected,
        Err(error) => return fail(&error, &meta(&set)),
    };
    if set.roots.len() == 1 {
        return match tools::sync_deadline(&selected[0].state, full, deadline) {
            Ok(mut report) => {
                report.as_object_mut().unwrap().remove("pending");
                ok(report, &meta(&set))
            }
            Err(error) => fail(&format!("{error} Retry sync for this root."), &meta(&set)),
        };
    }
    let mut reports = Vec::new();
    let mut partial = false;
    for entry in &selected {
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            partial = true;
            reports.push(json!({"rootId":entry.id,"complete":false,"reason":"time_budget","pending":entry.state.gate.pending_changes()}));
            continue;
        }
        match tools::sync_deadline(&entry.state, full, deadline) {
            Ok(mut report) => {
                report["rootId"] = json!(entry.id);
                report["complete"] = json!(true);
                report["semantic"] = crate::state::semantic_meta(
                    &entry.state.semantic.status(),
                    entry.state.semantic.get().map(|engine| engine.progress()),
                );
                reports.push(report);
            }
            Err(error) => {
                partial = true;
                reports.push(json!({"rootId":entry.id,"complete":false,"reason":"error","error":error,"pending":entry.state.gate.pending_changes()}));
            }
        }
    }
    drop(guard);
    let mut envelope = parse(ok(
        json!({"roots":reports,"complete":!partial,"full":full,"generation":set.generation,"recovery":if partial{Some("Retry sync with rootIds for each incomplete root. Completed roots retain their changes.")}else{None}}),
        &selected_meta(&set, &selected),
    ));
    envelope["meta"]["partial"] = json!(partial);
    envelope.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{feedback::Feedback, state::AppState, telemetry::Telemetry};
    use scout_retrieval::{FakeEmbedder, LineWindowChunker};
    use std::sync::Arc;
    fn call(workspace: &Workspace, name: &str, args: Value) -> Value {
        let args = args.as_object().cloned();
        parse(match name {
            "load" => load(workspace, args),
            "unload" => unload(workspace, args),
            "find" => find(workspace, args),
            "sync" => sync(workspace, args),
            _ => status(workspace),
        })
    }
    struct TestPause {
        entered: std::sync::mpsc::Receiver<()>,
        resume: std::sync::mpsc::Sender<()>,
    }
    impl TestPause {
        fn wait(&self) {
            self.entered
                .recv_timeout(Duration::from_secs(10))
                .expect("the test hook must be reached");
        }
        fn release(&self) {
            let _ = self.resume.send(());
        }
    }
    impl Drop for TestPause {
        fn drop(&mut self) {
            self.release();
        }
    }
    fn pause_hook() -> (Arc<dyn Fn() + Send + Sync>, TestPause) {
        let (entered, entry) = std::sync::mpsc::channel();
        let (resume, resumed) = std::sync::mpsc::channel();
        let resumed = Mutex::new(resumed);
        let hook = Arc::new(move || {
            let _ = entered.send(());
            let _ = resumed
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(10));
        });
        (
            hook,
            TestPause {
                entered: entry,
                resume,
            },
        )
    }
    fn tempdir() -> tempfile::TempDir {
        let parent = scout_core::root::canonical_dir(&std::env::temp_dir()).unwrap();
        tempfile::tempdir_in(parent).unwrap()
    }
    fn prepare(root: &std::path::Path, enabled: bool, model: &str) -> AppState {
        let state = AppState::prepare(
            root,
            Telemetry::init(true),
            Feedback::disabled(crate::feedback::reasons::NO_ENDPOINT),
            Some(enabled),
            false,
            &Default::default(),
            None,
            None,
        )
        .unwrap();
        state.engine.files();
        if enabled {
            let engine = scout_semantic::SemanticEngine::with_embedder(
                root,
                &root.join(".glider/scout/vectors"),
                Box::new(FakeEmbedder::new(32)),
                Box::new(LineWindowChunker::new(20, 0)),
                model,
            );
            engine.reconcile(
                state.engine.files().as_slice(),
                &|| false,
                scout_core::pool::Work::Interactive,
            );
            engine.mark_warm();
            state.semantic.install(Arc::new(engine));
            state.semantic.mark_ready();
        }
        state
    }
    fn pair() -> (tempfile::TempDir, tempfile::TempDir, Workspace) {
        let a = tempdir();
        let b = tempdir();
        for (root, name) in [(a.path(), "first"), (b.path(), "second")] {
            std::fs::write(
                root.join("same.rs"),
                format!("fn {name}() {{}} // needle\n"),
            )
            .unwrap();
        }
        let workspace = Workspace::from_prepared(vec![
            prepare(a.path(), false, "fake"),
            prepare(b.path(), false, "fake"),
        ]);
        (a, b, workspace)
    }
    fn request(root: &std::path::Path) -> RootRequest {
        RootRequest {
            root: root.to_path_buf(),
            semantic: None,
        }
    }
    #[test]
    fn failed_load_after_vector_drain_keeps_fuzzy_and_lexical_watcher_live() {
        let _lexical = crate::lexical_test_guard();
        let root = tempdir();
        std::fs::write(root.path().join("needle.rs"), "fn needle() {}\n").unwrap();
        let mut state = prepare(root.path(), false, "fake");
        state.activate();
        let workspace = Workspace::from_prepared(vec![state]);
        let before = workspace.snapshot();
        let old = before.roots[0].clone();
        let generation = before.generation;
        drop(before);
        *workspace.after_vector_drain_hook.lock().unwrap() =
            Some(Arc::new(|| Err("injected after vector drain".into())));
        assert!(
            workspace
                .load_roots(vec![request(root.path())], false, false)
                .is_err()
        );
        let after = workspace.snapshot();
        assert_eq!(after.generation, generation);
        assert!(Arc::ptr_eq(&after.roots[0].state, &old.state));
        assert!(!old.state.engine.is_retired());
        assert!(
            old.state
                .engine
                .fuzzy_files("needle", 0, 10)
                .hits
                .iter()
                .any(|hit| hit.path == "needle.rs")
        );
        std::fs::write(root.path().join("needle-new.rs"), "fn needle_new() {}\n").unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !old.state.engine.files().contains(&"needle-new.rs".into())
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            old.state.engine.files().contains(&"needle-new.rs".into()),
            "lexical background freshness survives rollback"
        );
        assert!(
            old.state
                .engine
                .fuzzy_files("needle-new", 0, 10)
                .hits
                .iter()
                .any(|hit| hit.path == "needle-new.rs")
        );
    }

    #[test]
    fn later_candidate_failure_leaves_every_published_lexical_service_live() {
        let _lexical = crate::lexical_test_guard();
        let a = tempdir();
        let b = tempdir();
        for root in [a.path(), b.path()] {
            std::fs::create_dir_all(root.join(".glider/scout")).unwrap();
            std::fs::write(root.join(".glider/scout/config.toml"), "frecency = false\n").unwrap();
            std::fs::write(root.join("same.rs"), "needle\n").unwrap();
        }
        let workspace = Workspace::from_prepared(vec![
            prepare(a.path(), false, "fake"),
            prepare(b.path(), false, "fake"),
        ]);
        let before = workspace.snapshot();
        let roots: Vec<_> = before
            .roots
            .iter()
            .map(|entry| (entry.state.paths.root.clone(), Arc::clone(&entry.state)))
            .collect();
        let generation = before.generation;
        drop(before);
        let later = if a.path() > b.path() {
            a.path()
        } else {
            b.path()
        };
        let index = later.join(".glider/scout/index");
        // The directory is unused by FFF when frecency is disabled.
        std::fs::remove_dir(&index).unwrap();
        std::fs::write(&index, "blocked layout").unwrap();
        assert!(
            workspace
                .load_roots(vec![request(a.path()), request(b.path())], false, true)
                .is_err()
        );
        let after = workspace.snapshot();
        assert_eq!(after.generation, generation);
        for (root, state) in roots {
            assert!(
                after.roots.iter().any(
                    |entry| entry.state.paths.root == root && Arc::ptr_eq(&entry.state, &state)
                )
            );
            assert!(!state.engine.is_retired());
            assert!(!state.engine.fuzzy_files("same", 0, 10).hits.is_empty());
        }
        std::fs::remove_file(index).unwrap();
    }

    #[test]
    fn nested_and_scoped_fuzzy_filters_do_not_spend_the_admitted_horizon() {
        let _lexical = crate::lexical_test_guard();
        let parent = tempdir();
        let child = parent.path().join("child");
        std::fs::create_dir(&child).unwrap();
        for i in 0..96 {
            std::fs::write(child.join(format!("needle-{i:03}.rs")), "needle\n").unwrap();
        }
        std::fs::write(
            parent.path().join("n_x_e_x_e_x_d_x_l_x_e.rs"),
            "a long unrelated prefix before needle\n",
        )
        .unwrap();
        // FFF content pages order equal-frecency files by modification time.
        // An explicit old timestamp makes every child precede the parent.
        std::fs::File::options()
            .write(true)
            .open(parent.path().join("n_x_e_x_e_x_d_x_l_x_e.rs"))
            .unwrap()
            .set_times(
                std::fs::FileTimes::new()
                    .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(946684800)),
            )
            .unwrap();
        let mut parent_state = prepare(parent.path(), false, "fake");
        parent_state.config.limits.fuzzy_pool = 1;
        let workspace =
            Workspace::from_prepared(vec![parent_state, prepare(&child, false, "fake")]);
        let set = workspace.snapshot();
        let parent_entry = set
            .roots
            .iter()
            .find(|entry| entry.state.paths.root == parent.path())
            .unwrap();
        let parent_id = parent_entry.id.clone();
        // Prove that excluded child hits rank ahead of the parent's admitted hit.
        assert!(
            parent_entry
                .state
                .engine
                .fuzzy_files("needle", 0, 10)
                .hits
                .iter()
                .all(|hit| hit.path.starts_with("child/"))
        );
        assert!(
            parent_entry
                .state
                .engine
                .fuzzy_content("needle", 0, 10, 5000)
                .hits
                .iter()
                .all(|hit| hit.path.starts_with("child/"))
        );
        drop(set);
        for target in ["files", "content"] {
            for scope in [
                json!({"rootIds":[parent_id]}),
                json!({"globs":["n_x_e_x_e_x_d_x_l_x_e.rs"]}),
            ] {
                let result = call(
                    &workspace,
                    "find",
                    json!({"query":"needle","target":target,"match":"fuzzy","scope":scope}),
                );
                assert_eq!(result["success"], true, "{result}");
                assert!(
                    result["data"]["matches"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|hit| hit["path"] == "n_x_e_x_e_x_d_x_l_x_e.rs"),
                    "{target}: {result}"
                );
            }
        }
    }

    #[test]
    fn discarded_backend_candidates_remain_bounded_without_a_query_deadline() {
        let _lexical = crate::lexical_test_guard();
        let parent = tempdir();
        let child = parent.path().join("child");
        std::fs::create_dir(&child).unwrap();
        for i in 0..4100 {
            std::fs::write(child.join(format!("needle-{i:04}.rs")), "needle\n").unwrap();
        }
        let mut parent_state = prepare(parent.path(), false, "fake");
        parent_state.config.limits.fuzzy_pool = 1;
        parent_state.config.limits.find_budget_ms = 0;
        let workspace =
            Workspace::from_prepared(vec![parent_state, prepare(&child, false, "fake")]);
        let parent_id = workspace
            .snapshot()
            .roots
            .iter()
            .find(|entry| entry.state.paths.root == parent.path())
            .unwrap()
            .id
            .clone();
        let set = workspace.snapshot();
        let selected = set.selected(Some(&json!([parent_id]))).unwrap();
        let params = tools::parse_find_params(
            &json!({"query":"needle","target":"files","match":"fuzzy"})
                .as_object()
                .cloned(),
        )
        .unwrap();
        let scope = ScopeFilter::build(&params).unwrap();
        let plan = router::resolve(&params, false);
        let (matches, partial, capped, coverage) =
            fuzzy(&set, &selected, &scope, &params, &plan, None, 10);
        assert!(partial);
        assert!(capped);
        assert_eq!(coverage[0]["complete"], false);
        assert_eq!(coverage[0]["reason"], "backend_candidate_cap");
        assert!(matches.is_empty());
        assert!(!fuzzy_budget_hints(&coverage).is_empty());
    }

    #[test]
    fn older_generation_readers_delay_retirement_of_reused_roots() {
        let _lexical = crate::lexical_test_guard();
        let (a, _b, workspace) = pair();
        let captured = workspace.snapshot();
        let old = captured
            .roots
            .iter()
            .find(|entry| entry.state.paths.root == a.path())
            .unwrap()
            .clone();
        let c = tempdir();
        workspace
            .load_roots(vec![request(c.path())], true, true)
            .unwrap();
        workspace.unload_selected(Some(&json!([old.id]))).unwrap();
        std::thread::sleep(Duration::from_millis(50));
        assert!(
            !old.state.engine.is_retired(),
            "S1 still admits work on the reused state after S2 removed it"
        );
        assert_eq!(old.state.engine.files().len(), 1);
        drop(captured);
        let end = Instant::now() + Duration::from_secs(2);
        while !old.state.engine.is_retired() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(old.state.engine.is_retired());
    }
    #[test]
    fn retirement_and_same_store_reopen_share_lifecycle_serialization() {
        let _lexical = crate::lexical_test_guard();
        let (a, _b, workspace) = pair();
        let workspace = Arc::new(workspace);
        let captured = workspace.snapshot();
        let old = captured
            .roots
            .iter()
            .find(|entry| entry.state.paths.root == a.path())
            .unwrap()
            .clone();
        workspace.unload_selected(Some(&json!([old.id]))).unwrap();
        let owner = workspace.build_lock.lock().unwrap();
        drop(captured);
        std::thread::sleep(Duration::from_millis(50));
        assert!(
            !old.state.engine.is_retired(),
            "reaper must hold lifecycle ownership before teardown"
        );
        let loading = workspace.clone();
        let root = a.path().to_path_buf();
        let (sent, received) = std::sync::mpsc::channel();
        let load = std::thread::spawn(move || {
            sent.send(loading.load_roots(vec![request(&root)], true, true))
                .unwrap();
        });
        assert!(received.recv_timeout(Duration::from_millis(30)).is_err());
        drop(owner);
        let loaded = received
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .unwrap();
        load.join().unwrap();
        let replacement = loaded
            .set
            .roots
            .iter()
            .find(|entry| entry.id == old.id)
            .unwrap();
        assert!(old.state.engine.is_retired());
        assert!(!replacement.state.engine.is_retired());
        assert!(!Arc::ptr_eq(&old.state, &replacement.state));
    }
    #[test]
    fn older_generation_readers_block_reconfiguration_before_quiescence() {
        let _lexical = crate::lexical_test_guard();
        let (a, _b, workspace) = pair();
        let captured = workspace.snapshot();
        let old = captured
            .roots
            .iter()
            .find(|entry| entry.state.paths.root == a.path())
            .unwrap()
            .clone();
        let c = tempdir();
        workspace
            .load_roots(vec![request(c.path())], true, true)
            .unwrap();
        let generation = workspace.snapshot().generation;
        std::fs::write(
            a.path().join(".glider/scout/config.toml"),
            "index-hidden = false\n",
        )
        .unwrap();
        assert!(
            workspace
                .load_roots_until(
                    vec![request(a.path())],
                    true,
                    true,
                    Instant::now() + Duration::from_millis(30)
                )
                .is_err()
        );
        assert!(!old.state.engine.is_retired());
        assert_eq!(workspace.snapshot().generation, generation);
        drop(captured);
        let update = workspace
            .load_roots_until(
                vec![request(a.path())],
                true,
                true,
                Instant::now() + Duration::from_secs(2),
            )
            .unwrap();
        assert!(update.set.generation > generation);
        assert!(!Arc::ptr_eq(
            &old.state,
            &update
                .set
                .roots
                .iter()
                .find(|entry| entry.id == old.id)
                .unwrap()
                .state
        ));
    }
    #[test]
    fn new_query_admission_waits_until_replacement_publishes() {
        let _lexical = crate::lexical_test_guard();
        let (a, _b, workspace) = pair();
        let workspace = Arc::new(workspace);
        std::thread::scope(|scope| {
            let (hook, pause) = pause_hook();
            *workspace.drain_hook.lock().unwrap() = Some(hook);
            std::fs::write(
                a.path().join(".glider/scout/config.toml"),
                "index-hidden = false\n",
            )
            .unwrap();
            let updating = workspace.clone();
            let root = a.path().to_path_buf();
            let update = scope.spawn(move || {
                updating
                    .load_roots(vec![request(&root)], true, true)
                    .unwrap()
                    .set
                    .generation
            });
            pause.wait();
            let querying = workspace.clone();
            let (sent, received) = std::sync::mpsc::channel();
            let query = scope.spawn(move || {
                let output = call(
                    &querying,
                    "find",
                    json!({"query":"needle","target":"content","match":"literal"}),
                );
                sent.send(output).unwrap();
            });
            assert!(
                received.recv_timeout(Duration::from_millis(30)).is_err(),
                "admission cannot capture the drained old set"
            );
            pause.release();
            let generation = update.join().unwrap();
            let output = received.recv_timeout(Duration::from_secs(2)).unwrap();
            query.join().unwrap();
            assert_eq!(output["success"], true, "{output}");
            assert_eq!(output["meta"]["generation"], generation);
        });
    }
    #[test]
    fn full_sync_releases_preliminary_snapshot_before_lifecycle_wait() {
        let _lexical = crate::lexical_test_guard();
        let (_a, _b, workspace) = pair();
        let workspace = Arc::new(workspace);
        let previous = Arc::downgrade(&workspace.snapshot());
        let owner = workspace.build_lock.lock().unwrap();
        let (hook, pause) = pause_hook();
        *workspace.sync_lifecycle_wait_hook.lock().unwrap() = Some(hook);
        let syncing = workspace.clone();
        let sync = std::thread::spawn(move || call(&syncing, "sync", json!({"full":true})));
        pause.wait();
        assert_eq!(
            previous.strong_count(),
            1,
            "full sync must release its preliminary reader before waiting for lifecycle ownership"
        );
        let current = workspace.snapshot();
        let generation = current.generation + 1;
        workspace.publish_fixture(Arc::new(WorkspaceSet {
            generation,
            roots: current.roots.clone(),
            policy: current.policy.clone(),
            policy_root: current.policy_root.clone(),
        }));
        drop(current);
        pause.release();
        drop(owner);
        let synced = sync.join().unwrap();
        assert_eq!(synced["success"], true, "{synced}");
        assert_eq!(synced["meta"]["generation"], generation);
    }
    #[test]
    fn unload_admits_after_replacement_and_uses_its_actual_root_set() {
        let _lexical = crate::lexical_test_guard();
        for selective in [false, true] {
            let (a, b, workspace) = pair();
            let c = tempdir();
            let replacement = prepare(c.path(), false, "fake");
            let workspace = Arc::new(workspace);
            let previous = Arc::downgrade(&workspace.snapshot());
            let removed_before = workspace
                .snapshot()
                .roots
                .iter()
                .find(|entry| entry.state.paths.root == b.path())
                .unwrap()
                .id
                .clone();
            let owner = workspace.build_lock.lock().unwrap();
            let (hook, pause) = pause_hook();
            *workspace.unload_admission_hook.lock().unwrap() = Some(hook);
            let unloading = workspace.clone();
            let unload = std::thread::spawn(move || {
                call(
                    &unloading,
                    "unload",
                    if selective {
                        json!({"rootIds":[removed_before]})
                    } else {
                        json!({})
                    },
                )
            });
            pause.wait();
            assert_eq!(
                previous.strong_count(),
                1,
                "unload cannot retain an admitted old reader while waiting for lifecycle ownership"
            );
            let current = workspace.snapshot();
            let generation = current.generation + 1;
            let kept = current
                .roots
                .iter()
                .find(|entry| entry.state.paths.root == a.path())
                .unwrap()
                .clone();
            let mut roots = vec![
                kept,
                RootEntry {
                    id: "fixture-root-c".into(),
                    state: Arc::new(replacement),
                    semantic_override: None,
                },
            ];
            roots.sort_by(|a, b| a.id.cmp(&b.id));
            let expected_removed = roots
                .iter()
                .map(|entry| entry.id.clone())
                .collect::<Vec<_>>();
            workspace.publish_fixture(Arc::new(WorkspaceSet {
                generation,
                roots,
                policy: current.policy.clone(),
                policy_root: current.policy_root.clone(),
            }));
            drop(current);
            pause.release();
            drop(owner);
            let output = unload.join().unwrap();
            if selective {
                assert_eq!(output["success"], false, "{output}");
                assert!(output["error"].as_str().unwrap().contains("Unknown rootId"));
                assert_eq!(workspace.snapshot().generation, generation);
                assert_eq!(workspace.snapshot().roots.len(), 2);
            } else {
                assert_eq!(output["success"], true, "{output}");
                assert_eq!(output["data"]["removed"], json!(expected_removed));
                assert_eq!(output["meta"]["generation"], generation + 1);
                assert!(workspace.snapshot().roots.is_empty());
            }
        }
    }
    #[test]
    fn named_add_restores_frozen_semantic_state_instead_of_reusing_it() {
        let _lexical = crate::lexical_test_guard();
        let a = tempdir();
        let b = tempdir();
        std::fs::create_dir_all(a.path().join(".glider/scout")).unwrap();
        std::fs::write(
            a.path().join(".glider/scout/config.toml"),
            "[semantic]\nenabled = true\nmodel = \"no-such-test-model\"\n",
        )
        .unwrap();
        let first = prepare(a.path(), true, "no-such-test-model");
        let workspace = Workspace::from_prepared(vec![first, prepare(b.path(), false, "fake")]);
        let old = workspace
            .snapshot()
            .roots
            .iter()
            .find(|entry| entry.state.paths.root == a.path())
            .unwrap()
            .state
            .clone();
        let frozen = "The root writer froze for replacement.";
        old.semantic
            .set_status(crate::state::SemanticStatus::Unavailable(frozen.into()));
        let generation = workspace.snapshot().generation;
        let update = workspace
            .load_roots(vec![request(a.path())], true, true)
            .unwrap();
        let restored = &update
            .set
            .roots
            .iter()
            .find(|entry| entry.state.paths.root == a.path())
            .unwrap()
            .state;
        assert!(update.set.generation > generation);
        assert!(!Arc::ptr_eq(&old, restored));
        assert!(restored.config.semantic.enabled);
        assert!(!restored.engine.is_retired());
        assert!(
            !matches!(restored.semantic.status(), crate::state::SemanticStatus::Unavailable(reason) if reason == frozen)
        );
    }
    #[test]
    fn initial_membership_and_symbol_discovery_observe_the_deadline() {
        let _lexical = crate::lexical_test_guard();
        let a = tempdir();
        let b = tempdir();
        let mut first = AppState::prepare(
            a.path(),
            Telemetry::init(true),
            Feedback::disabled(crate::feedback::reasons::NO_ENDPOINT),
            Some(false),
            false,
            &Default::default(),
            None,
            None,
        )
        .unwrap();
        first.config.limits.find_budget_ms = 20;
        let pool = first.pool.clone();
        let second = prepare(b.path(), false, "same");
        let workspace = Workspace::from_prepared(vec![first, second]);
        let held = pool.lease(pool.capacity());
        let started = Instant::now();
        let result = call(
            &workspace,
            "find",
            json!({"query":"marker","target":"symbols"}),
        );
        assert_eq!(result["success"], false, "{result}");
        assert!(started.elapsed() < Duration::from_millis(500));
        let c = tempdir();
        let generation = workspace.snapshot().generation;
        assert!(
            workspace
                .load_roots_until(
                    vec![request(c.path())],
                    true,
                    true,
                    Instant::now() + Duration::from_millis(20)
                )
                .is_err()
        );
        assert_eq!(workspace.snapshot().generation, generation);
        drop(held);
        let root = workspace
            .snapshot()
            .roots
            .iter()
            .find(|entry| entry.state.paths.root == a.path())
            .unwrap()
            .state
            .clone();
        assert!(root.engine.files_deadline(None).unwrap().is_empty());
        let held = pool.lease(pool.capacity());
        assert!(
            root.engine
                .files_deadline(Some(Instant::now() - Duration::from_millis(1)))
                .unwrap()
                .is_empty(),
            "initialized empty membership must not acquire another walk lease"
        );
        drop(held);
    }
    #[test]
    fn all_ranked_routes_reject_foreign_or_malformed_scan_tokens_and_skip() {
        let _lexical = crate::lexical_test_guard();
        let a = tempdir();
        let b = tempdir();
        std::fs::write(a.path().join("a.rs"), "fn marker() {}\n").unwrap();
        std::fs::write(b.path().join("marker.cpp"), "void marker() {}\n").unwrap();
        let workspace = Workspace::from_prepared(vec![
            prepare(a.path(), true, "same"),
            prepare(b.path(), true, "same"),
        ]);
        let set = workspace.snapshot();
        let original = json!({"query":"marker","target":"content","match":"literal"})
            .as_object()
            .cloned();
        let token = workspace
            .scan_cache
            .capture(Resume {
                key: query_key(&workspace, &set, &set.roots, &original),
                root_id: set.roots[0].id.clone(),
                at: "a.rs".into(),
                membership: "fixture".into(),
                prefixes: Vec::new(),
            })
            .unwrap();
        for (target, mode) in [
            ("files", "fuzzy"),
            ("content", "fuzzy"),
            ("symbols", "auto"),
            ("semantic", "auto"),
        ] {
            for token in [&token, "malformed", "fuzzy:malformed"] {
                for skip in [0, 1] {
                    let result = call(
                        &workspace,
                        "find",
                        json!({"query":"marker","target":target,"match":mode,"continuationToken":token,"skip":skip}),
                    );
                    assert_eq!(
                        result["success"], false,
                        "{target}/{mode}/{token}/{skip}: {result}"
                    );
                    assert!(
                        result["error"].as_str().unwrap().contains("token")
                            || result["error"].as_str().unwrap().contains("Token")
                    );
                }
            }
        }
    }
    #[test]
    fn full_sync_admission_is_bounded_from_one_root() {
        let _lexical = crate::lexical_test_guard();
        let a = tempdir();
        let b = tempdir();
        let mut first = prepare(a.path(), false, "same");
        first.config.limits.sync_budget_ms = 25;
        let second = Arc::new(prepare(b.path(), false, "same"));
        let workspace = Workspace::from_prepared(vec![first]);
        std::thread::scope(|scope| {
            let owner = workspace.build_lock.lock().unwrap();
            let (hook, pause) = pause_hook();
            *workspace.sync_lifecycle_wait_hook.lock().unwrap() = Some(hook);
            let (sent, received) = std::sync::mpsc::channel();
            let syncing = &workspace;
            let sync = scope.spawn(move || {
                let _ = sent.send(call(syncing, "sync", json!({"full":true})));
            });
            pause.wait();
            let initial = workspace.snapshot();
            let mut roots = initial.roots.clone();
            roots.push(RootEntry {
                id: "fixture-added-root".into(),
                state: second,
                semantic_override: None,
            });
            let mut policy = initial.policy.clone();
            policy.limits.sync_budget_ms = 100;
            workspace.publish_fixture(Arc::new(WorkspaceSet {
                generation: initial.generation + 1,
                roots,
                policy,
                policy_root: initial.policy_root.clone(),
            }));
            drop(initial);
            pause.release();
            let response = received.recv_timeout(Duration::from_secs(2));
            drop(owner);
            sync.join().unwrap();
            let response =
                response.expect("admission must finish while the lifecycle owner remains held");
            assert_eq!(response["success"], false, "{response}");
            assert!(
                response["error"]
                    .as_str()
                    .unwrap()
                    .contains("lifecycle owner"),
                "{response}"
            );
        });
    }
    #[test]
    fn strict_deadline_before_collection_retains_resolved_route() {
        let _lexical = crate::lexical_test_guard();
        let (_a, _b, workspace) = pair();
        let set = workspace.snapshot();
        for (target, mode) in [("auto", "literal"), ("files", "word"), ("symbols", "auto")] {
            let args = json!({"query":"needle","target":target,"match":mode})
                .as_object()
                .cloned();
            let params = tools::parse_find_params(&args).unwrap();
            let scope = ScopeFilter::build(&params).unwrap();
            let plan = router::resolve(&params, false);
            let result = parse(strict(
                &workspace,
                &set,
                &set.roots,
                &scope,
                &params,
                args.clone(),
                "expired-test",
                Some(Instant::now() - Duration::from_millis(1)),
            ));
            assert_eq!(result["success"], true, "{result}");
            assert_eq!(result["meta"]["partial"], true);
            assert_eq!(result["data"]["route"]["target"], plan.route_target);
            assert_eq!(result["data"]["route"]["match"], plan.route_match);
            assert_eq!(result["data"]["route"]["tier"], plan.route_tier);
            if target == "auto" {
                let compact = parse(crate::response::render(
                    "find",
                    &args,
                    crate::response::Detail::Compact,
                    result.to_string(),
                ));
                assert_eq!(compact["route"], result["data"]["route"]);
            }
        }
    }
    #[test]
    fn ranked_queries_omit_undefined_aggregate_scan_counts() {
        let _lexical = crate::lexical_test_guard();
        let a = tempdir();
        let b = tempdir();
        for root in [a.path(), b.path()] {
            std::fs::write(root.join("needle.rs"), "fn needle() {}\n").unwrap();
        }
        let workspace = Workspace::from_prepared(vec![
            prepare(a.path(), true, "same"),
            prepare(b.path(), true, "same"),
        ]);
        for args in [
            json!({"query":"needle","target":"files","match":"fuzzy"}),
            json!({"query":"needle","target":"semantic"}),
        ] {
            let result = call(&workspace, "find", args.clone());
            assert_eq!(result["success"], true, "{result}");
            assert!(
                !result["data"]["matches"].as_array().unwrap().is_empty(),
                "{result}"
            );
            for field in ["scannedFiles", "inScopeFiles"] {
                assert!(
                    result["data"]["coverage"].get(field).is_none(),
                    "ranked coverage must not invent {field}: {result}"
                );
            }
            let compact = parse(crate::response::render(
                "find",
                &args.as_object().cloned(),
                crate::response::Detail::Compact,
                result.to_string(),
            ));
            assert!(compact["coverage"].get("inScopeFiles").is_none());
        }
        let strict = call(
            &workspace,
            "find",
            json!({"query":"needle","target":"content","match":"literal"}),
        );
        assert_eq!(strict["data"]["coverage"]["inScopeFiles"], 2);
        assert_eq!(strict["data"]["coverage"]["scannedFiles"], 2);
    }
    #[test]
    fn unloaded_answers_use_captured_generation_after_publication() {
        let _lexical = crate::lexical_test_guard();
        let (_a, _b, workspace) = pair();
        let loaded = workspace.snapshot();
        let empty = Arc::new(WorkspaceSet {
            generation: u64::MAX / 2,
            roots: Vec::new(),
            policy: loaded.policy.clone(),
            policy_root: loaded.policy_root.clone(),
        });
        workspace.publish_fixture(Arc::clone(&empty));
        for tool in ["find", "sync"] {
            let response = call(&workspace, tool, json!({"query":"needle"}));
            assert_eq!(response["success"], false);
            assert_eq!(response["meta"]["generation"], empty.generation);
        }
        workspace.publish_fixture(Arc::clone(&loaded));
        let captured = parse(status_set(&workspace, &empty));
        assert_eq!(captured["data"]["loaded"], false);
        assert_eq!(captured["meta"]["generation"], empty.generation);
        assert_eq!(parse(status(&workspace))["data"]["loaded"], true);
    }
    #[test]
    fn idle_reaper_releases_lifecycle_owner_before_its_pause() {
        let _lexical = crate::lexical_test_guard();
        let (_a, _b, workspace) = pair();
        let (hook, pause) = pause_hook();
        *workspace.reaper_idle_hook.lock().unwrap() = Some(hook);
        pause.wait();
        *workspace.reaper_idle_hook.lock().unwrap() = None;
        let owner = workspace.build_lock.try_lock();
        pause.release();
        assert!(
            owner.is_ok(),
            "an idle reaper must release lifecycle ownership before it waits"
        );
    }
    #[test]
    fn selected_revision_vector_detects_a_change_below_the_maximum() {
        let _lexical = crate::lexical_test_guard();
        let (_a, _b, workspace) = pair();
        let set = workspace.snapshot();
        for _ in 0..10 {
            set.roots[0].state.gate.rebuild_under_lock(|| {});
        }
        let before = parse(ok(json!({}), &meta(&set)));
        set.roots[1].state.gate.rebuild_under_lock(|| {});
        let after = parse(ok(json!({}), &meta(&set)));
        assert_eq!(before["meta"]["indexRevision"], 10);
        assert_eq!(after["meta"]["indexRevision"], 10);
        assert_ne!(
            before["meta"]["rootRevisions"],
            after["meta"]["rootRevisions"]
        );
        let selected_id = set.roots[1].id.clone();
        drop(set);
        let selected = call(
            &workspace,
            "find",
            json!({"query":"needle","target":"content","match":"literal","scope":{"rootIds":[selected_id]}}),
        );
        assert_eq!(
            selected["meta"]["rootRevisions"].as_array().unwrap().len(),
            1,
            "{selected}"
        );
        assert_eq!(selected["meta"]["rootRevisions"][0]["rootId"], selected_id);
        assert_eq!(selected["meta"]["indexRevision"], 1);
    }
    #[test]
    fn malformed_find_preserves_active_generation_and_revisions() {
        let _lexical = crate::lexical_test_guard();
        let (_a, _b, workspace) = pair();
        let set = workspace.snapshot();
        set.roots[0].state.gate.rebuild_under_lock(|| {});
        let generation = set.generation;
        drop(set);
        for args in [
            json!({"query":null}),
            json!({"query":"needle","match":"invalid"}),
        ] {
            let refused = call(&workspace, "find", args);
            assert_eq!(refused["success"], false, "{refused}");
            assert_eq!(refused["meta"]["generation"], generation);
            assert_eq!(refused["meta"]["indexRevision"], 1);
            assert_eq!(
                refused["meta"]["rootRevisions"].as_array().unwrap().len(),
                2
            );
        }
    }
    #[test]
    fn aggregate_routes_emit_one_event_for_strict_fuzzy_and_semantic() {
        let _lexical = crate::lexical_test_guard();
        let a = tempdir();
        let b = tempdir();
        for root in [a.path(), b.path()] {
            std::fs::write(root.join("needle.rs"), "fn needle() {}\n").unwrap();
        }
        let posts = Arc::new(Mutex::new(Vec::new()));
        let captured = posts.clone();
        let state_dir = tempdir();
        let telemetry = Telemetry::init_with(
            Some("http://localhost/test".into()),
            false,
            Some(state_dir.path().to_path_buf()),
            Box::new(move |_, body| {
                captured.lock().unwrap().push(body.to_string());
                Ok(())
            }),
        );
        let mut first = prepare(a.path(), true, "same");
        let mut second = prepare(b.path(), true, "same");
        first.telemetry = telemetry.clone();
        second.telemetry = telemetry.clone();
        let workspace = Workspace::from_prepared(vec![first, second]);
        let results = [
            call(
                &workspace,
                "find",
                json!({"query":"needle","target":"content","match":"literal"}),
            ),
            call(
                &workspace,
                "find",
                json!({"query":"needle","target":"files","match":"fuzzy"}),
            ),
            call(
                &workspace,
                "find",
                json!({"query":"needle","target":"semantic"}),
            ),
        ];
        telemetry.flush_and_shutdown();
        let batches: Vec<Value> = posts
            .lock()
            .unwrap()
            .iter()
            .map(|body| serde_json::from_str(body).unwrap())
            .collect();
        let events: Vec<_> = batches
            .iter()
            .flat_map(|batch| batch["events"].as_array().unwrap())
            .filter(|event| event["type"] == "find_route")
            .collect();
        assert_eq!(
            events.len(),
            results.len(),
            "one event per aggregate answer"
        );
        for (result, event) in results.iter().zip(events) {
            assert_eq!(result["success"], true, "{result}");
            assert_eq!(event["resolvedTarget"], result["data"]["route"]["target"]);
            assert_eq!(event["resolvedMatch"], result["data"]["route"]["match"]);
            assert_eq!(event["tier"], result["data"]["route"]["tier"]);
            assert_eq!(event["partial"], result["meta"]["partial"]);
            assert_eq!(event["exhaustive"], result["data"]["exhaustive"]);
            assert_eq!(event["degraded"], !result["meta"]["degraded"].is_null());
            assert_eq!(
                event["hasMatches"],
                !result["data"]["matches"].as_array().unwrap().is_empty()
            );
        }
    }
    #[test]
    fn full_sync_uses_the_admitted_root_policy_and_original_start() {
        let _lexical = crate::lexical_test_guard();
        for initially_multi in [false, true] {
            let a = tempdir();
            let b = tempdir();
            std::fs::write(a.path().join("a.rs"), "fn needle() {}\n").unwrap();
            std::fs::write(b.path().join("b.rs"), "fn needle() {}\n").unwrap();
            let mut first = prepare(a.path(), false, "same");
            if initially_multi {
                first.config.limits.sync_budget_ms = 1;
            }
            let second = prepare(b.path(), false, "same");
            let (workspace, extra) = if initially_multi {
                (Workspace::from_prepared(vec![first, second]), None)
            } else {
                (
                    Workspace::from_prepared(vec![first]),
                    Some(Arc::new(second)),
                )
            };
            let workspace = Arc::new(workspace);
            let owner = workspace.build_lock.lock().unwrap();
            let (hook, pause) = pause_hook();
            *workspace.sync_lifecycle_wait_hook.lock().unwrap() = Some(hook);
            let syncing = workspace.clone();
            let sync = std::thread::spawn(move || call(&syncing, "sync", json!({"full":true})));
            pause.wait();
            let current = workspace.snapshot();
            let mut roots = current.roots.clone();
            if initially_multi {
                roots.truncate(1);
            } else {
                let state = extra.unwrap();
                roots.push(RootEntry {
                    id: "fixture-added-root".into(),
                    state,
                    semantic_override: None,
                });
                roots.sort_by(|a, b| a.id.cmp(&b.id));
            }
            let mut policy = current.policy.clone();
            policy.limits.sync_budget_ms = 1;
            workspace.publish_fixture(Arc::new(WorkspaceSet {
                generation: current.generation + 1,
                roots,
                policy,
                policy_root: current.policy_root.clone(),
            }));
            drop(current);
            std::thread::sleep(Duration::from_millis(5));
            drop(owner);
            pause.release();
            let result = sync.join().unwrap();
            assert_eq!(result["success"], true, "{result}");
            if initially_multi {
                assert_eq!(
                    result["meta"]["partial"], false,
                    "a single-root sync keeps its legacy policy: {result}"
                );
            } else {
                assert_eq!(
                    result["meta"]["partial"], true,
                    "the newly admitted multi-root budget includes the wait: {result}"
                );
                assert!(
                    result["data"]["roots"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .all(|root| root["reason"] == "time_budget")
                );
            }
        }
    }
    #[test]
    fn strict_search_counts_and_pages_one_root_qualified_union() {
        let _lexical = crate::lexical_test_guard();
        let (_a, _b, workspace) = pair();
        let first = call(
            &workspace,
            "find",
            json!({"query":"needle","target":"content","match":"literal","take":1}),
        );
        assert_eq!(first["success"], true);
        assert_eq!(first["data"]["paging"]["total"], 2);
        assert_eq!(first["data"]["matches"].as_array().unwrap().len(), 1);
        let second = call(
            &workspace,
            "find",
            json!({"query":"needle","target":"content","match":"literal","take":1,"skip":1}),
        );
        assert_eq!(
            first["meta"]["pageIdentity"],
            second["meta"]["pageIdentity"]
        );
        assert_ne!(
            first["data"]["matches"][0]["rootId"],
            second["data"]["matches"][0]["rootId"]
        );
        assert_eq!(
            first["data"]["coverage"]["roots"].as_array().unwrap().len(),
            2
        );
        let miss = call(
            &workspace,
            "find",
            json!({"query":"absent_everywhere","target":"content","match":"literal"}),
        );
        assert_eq!(miss["data"]["exhaustive"], true);
        assert_eq!(miss["data"]["paging"]["total"], 0);
    }
    #[test]
    fn invalid_selectors_and_loads_preserve_membership_and_generation() {
        let _lexical = crate::lexical_test_guard();
        let (a, _b, workspace) = pair();
        let before = workspace.snapshot();
        for selector in [
            json!([]),
            json!(["unknown"]),
            json!([before.roots[0].id, before.roots[0].id]),
            json!([42]),
        ] {
            assert_eq!(
                call(
                    &workspace,
                    "find",
                    json!({"query":"needle","scope":{"rootIds":selector}})
                )["success"],
                false
            );
            assert_eq!(
                call(&workspace, "unload", json!({"rootIds":selector}))["success"],
                false
            );
            assert_eq!(workspace.snapshot().generation, before.generation);
        }
        let bad = call(
            &workspace,
            "load",
            json!({"roots":[{"root":a.path()},{"root":a.path().join("missing")}],"acknowledge":true}),
        );
        assert_eq!(bad["success"], false);
        assert_eq!(workspace.snapshot().generation, before.generation);
        assert_eq!(
            call(
                &workspace,
                "load",
                json!({"root":a.path(),"roots":[{"root":a.path()}]})
            )["success"],
            false
        );
    }
    #[test]
    fn add_noop_and_selective_unload_preserve_unnamed_roots() {
        let _lexical = crate::lexical_test_guard();
        let (a, _b, workspace) = pair();
        let before = workspace.snapshot();
        let loaded = call(
            &workspace,
            "load",
            json!({"mode":"add","roots":[{"root":a.path()}],"acknowledge":true}),
        );
        assert_eq!(loaded["success"], true);
        assert_eq!(workspace.snapshot().generation, before.generation);
        let id = before.roots[0].id.clone();
        let result = call(&workspace, "unload", json!({"rootIds":[id]}));
        assert_eq!(result["success"], true);
        assert_eq!(workspace.snapshot().roots.len(), 1);
        assert_eq!(call(&workspace, "unload", json!({}))["success"], true);
        let generation = workspace.snapshot().generation;
        assert_eq!(call(&workspace, "unload", json!({}))["success"], true);
        assert_eq!(workspace.snapshot().generation, generation);
    }
    #[test]
    fn mixed_symbols_collect_beyond_root_page_max_and_save_one_union() {
        let _lexical = crate::lexical_test_guard();
        let native = tempdir();
        let fallback = tempdir();
        let source = (0..250)
            .map(|index| format!("fn marker_{index:03}() {{}}\n"))
            .collect::<String>();
        std::fs::write(native.path().join("same.rs"), source).unwrap();
        std::fs::write(fallback.path().join("marker.cpp"), "void marker() {}\n").unwrap();
        let workspace = Workspace::from_prepared(vec![
            prepare(native.path(), false, "same"),
            prepare(fallback.path(), false, "same"),
        ]);
        let query = json!({"query":"marker","target":"symbols","skip":249,"take":1});
        let result = call(&workspace, "find", query);
        assert_eq!(result["success"], true, "{result}");
        assert_eq!(result["data"]["route"]["tier"], "mixed");
        assert_eq!(
            result["data"]["matches"][0]["symbol"]["name"], "marker_249",
            "the bounded native collector must pass the root take-max: {result}"
        );
        assert!(
            result["data"]["paging"]["total"].as_u64().unwrap() > 250,
            "{result}"
        );
        let token = result["data"]["continuationToken"].clone();
        assert!(token.is_string(), "{result}");
        std::fs::write(native.path().join("same.rs"), "fn changed() {}\n").unwrap();
        std::fs::write(fallback.path().join("marker.cpp"), "void changed() {}\n").unwrap();
        assert_eq!(
            call(
                &workspace,
                "load",
                json!({"mode":"add","roots":[{"root":fallback.path()}],"acknowledge":true})
            )["success"],
            true
        );
        let next = call(
            &workspace,
            "find",
            json!({"query":"marker","target":"symbols","continuationToken":token,"take":1}),
        );
        assert_eq!(next["success"], true, "{next}");
        assert_eq!(next["meta"]["pageIdentity"], result["meta"]["pageIdentity"]);
        assert!(
            next["data"]["matches"][0]["score"].is_number(),
            "the next page crosses into the saved fuzzy lane: {next}"
        );
        assert_ne!(
            next["data"]["matches"][0]["rootId"],
            result["data"]["matches"][0]["rootId"]
        );
    }
    #[test]
    fn mixed_symbol_horizons_share_one_candidate_cap() {
        let _lexical = crate::lexical_test_guard();
        let native = tempdir();
        let fallback = tempdir();
        std::fs::write(
            native.path().join("a.rs"),
            (0..250)
                .map(|i| format!("fn marker_{i}() {{}}\n"))
                .collect::<String>(),
        )
        .unwrap();
        for i in 0..20 {
            std::fs::write(
                fallback.path().join(format!("marker_{i}.cpp")),
                "void marker() {}\n",
            )
            .unwrap();
        }
        let mut first = prepare(native.path(), false, "same");
        first.config.limits.fuzzy_pool = 1;
        let workspace =
            Workspace::from_prepared(vec![first, prepare(fallback.path(), false, "same")]);
        let result = call(
            &workspace,
            "find",
            json!({"query":"marker","target":"symbols","take":200}),
        );
        assert_eq!(result["success"], true, "{result}");
        assert!(
            result["data"]["matches"].as_array().unwrap().len() <= 10,
            "{result}"
        );
        assert_eq!(result["data"]["ranking"]["nativeCandidateCap"], 5);
        assert_eq!(result["data"]["ranking"]["fuzzyCandidateCap"], 5);
        assert_eq!(result["data"]["paging"]["totalIsFloor"], true);
        assert!(
            result["data"]["matches"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["score"].is_number()),
            "native candidates must leave a bounded fallback horizon: {result}"
        );
    }
    #[test]
    fn lexical_scans_do_not_consume_the_structural_parse_cap() {
        let _lexical = crate::lexical_test_guard();
        let a = tempdir();
        let b = tempdir();
        for root in [a.path(), b.path()] {
            std::fs::write(root.join("a.rs"), "fn marker() {}\n").unwrap();
        }
        let mut first = prepare(a.path(), false, "same");
        first.config.limits.structural_parse_cap = 0;
        let workspace = Workspace::from_prepared(vec![first, prepare(b.path(), false, "same")]);
        let result = call(
            &workspace,
            "find",
            json!({"query":"marker","target":"content","match":"literal"}),
        );
        assert_eq!(result["data"]["paging"]["total"], 2, "{result}");
        assert_eq!(result["data"]["exhaustive"], true, "{result}");
    }
    #[test]
    fn equal_effective_configuration_refreshes_named_semantic_provenance() {
        let _lexical = crate::lexical_test_guard();
        let (a, _b, workspace) = pair();
        let source = |workspace: &Workspace| {
            let set = workspace.snapshot();
            let entry = set
                .roots
                .iter()
                .find(|entry| entry.state.paths.root == a.path())
                .unwrap();
            semantic_source(workspace, entry)
        };
        assert_eq!(source(&workspace), "default");
        let path = a.path().join(".glider/scout/config.toml");
        std::fs::write(&path, "[semantic]\nenabled = false\n").unwrap();
        let generation = workspace.snapshot().generation;
        let result = call(
            &workspace,
            "load",
            json!({"mode":"add","roots":[{"root":a.path()}],"acknowledge":true}),
        );
        assert_eq!(result["success"], true, "{result}");
        assert!(workspace.snapshot().generation > generation);
        assert_eq!(source(&workspace), "root-config");
        std::fs::remove_file(path).unwrap();
        let result = call(
            &workspace,
            "load",
            json!({"mode":"add","roots":[{"root":a.path()}],"acknowledge":true}),
        );
        assert_eq!(result["success"], true, "{result}");
        assert_eq!(source(&workspace), "default");
    }
    #[test]
    fn configuration_reload_and_override_omission_are_root_local() {
        let _lexical = crate::lexical_test_guard();
        let (a, _b, workspace) = pair();
        let roots = workspace.snapshot();
        let other = roots
            .roots
            .iter()
            .find(|entry| entry.state.paths.root != a.path())
            .unwrap()
            .state
            .clone();
        drop(roots);
        let result = call(
            &workspace,
            "load",
            json!({"mode":"add","roots":[{"root":a.path(),"semantic":false}],"acknowledge":true}),
        );
        assert_eq!(result["success"], true);
        assert_eq!(
            call(
                &workspace,
                "load",
                json!({"mode":"add","roots":[{"root":a.path()}],"acknowledge":true})
            )["success"],
            true
        );
        let set = workspace.snapshot();
        assert_eq!(
            set.roots
                .iter()
                .find(|entry| entry.state.paths.root == a.path())
                .unwrap()
                .semantic_override,
            Some(false)
        );
        assert!(
            set.roots
                .iter()
                .any(|entry| Arc::ptr_eq(&entry.state, &other))
        );
        drop(set);
        std::fs::write(
            a.path().join(".glider/scout/config.toml"),
            "index-hidden = false\n",
        )
        .unwrap();
        assert_eq!(
            call(
                &workspace,
                "load",
                json!({"mode":"add","roots":[{"root":a.path(),"semantic":null}],"acknowledge":true})
            )["success"],
            true
        );
        let set = workspace.snapshot();
        let entry = set
            .roots
            .iter()
            .find(|entry| entry.state.paths.root == a.path())
            .unwrap();
        assert_eq!(entry.semantic_override, None);
        assert!(!entry.state.config.index_hidden);
        assert!(
            set.roots
                .iter()
                .any(|entry| Arc::ptr_eq(&entry.state, &other))
        );
    }
    #[test]
    fn nested_ownership_applies_before_strict_symbols_and_structural_counts() {
        let _lexical = crate::lexical_test_guard();
        let parent = tempdir();
        let child = parent.path().join("worktrees/child");
        std::fs::create_dir_all(&child).unwrap();
        std::fs::write(parent.path().join("parent.rs"), "fn needle() {}\n").unwrap();
        std::fs::write(child.join("child.rs"), "fn needle() {}\n").unwrap();
        let workspace = Workspace::from_prepared(vec![
            prepare(parent.path(), false, "fake"),
            prepare(&child, false, "fake"),
        ]);
        for args in [
            json!({"query":"needle","target":"content","match":"literal"}),
            json!({"query":"needle","target":"symbols"}),
            json!({"query":"fn $NAME() { $$$ }","target":"structural"}),
        ] {
            let result = call(&workspace, "find", args);
            assert_eq!(result["success"], true);
            assert_eq!(result["data"]["paging"]["total"], 2, "{result}");
            assert!(
                result["data"]["matches"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|item| !item["path"].as_str().unwrap().starts_with("worktrees/"))
            );
        }
    }
    #[test]
    fn parent_only_identity_ignores_excluded_child_edits() {
        let _lexical = crate::lexical_test_guard();
        let parent = tempdir();
        let child = parent.path().join("child");
        std::fs::create_dir(&child).unwrap();
        for name in ["a.rs", "b.rs"] {
            std::fs::write(parent.path().join(name), "fn needle() {}\n").unwrap();
        }
        std::fs::write(child.join("child.rs"), "fn needle() {}\n").unwrap();
        let workspace = Workspace::from_prepared(vec![
            prepare(parent.path(), false, "fake"),
            prepare(&child, false, "fake"),
        ]);
        let set = workspace.snapshot();
        let parent_id = set
            .roots
            .iter()
            .find(|entry| entry.state.paths.root == parent.path())
            .unwrap()
            .id
            .clone();
        drop(set);
        let args = json!({"query":"needle","target":"content","match":"literal","scope":{"rootIds":[parent_id]},"take":1});
        let before = call(&workspace, "find", args.clone());
        std::fs::write(child.join("child.rs"), "fn changed_child() {}\n").unwrap();
        let after = call(&workspace, "find", args.clone());
        assert_eq!(
            before["meta"]["pageIdentity"],
            after["meta"]["pageIdentity"]
        );
        std::fs::write(
            parent.path().join("a.rs"),
            "fn needle() {} // changed parent\n",
        )
        .unwrap();
        let owned_edit = call(&workspace, "find", args);
        assert_ne!(
            before["meta"]["pageIdentity"],
            owned_edit["meta"]["pageIdentity"]
        );
    }
    #[test]
    fn semantic_union_discloses_disabled_roots_and_diversifies_by_root() {
        let _lexical = crate::lexical_test_guard();
        let a = tempdir();
        let b = tempdir();
        let c = tempdir();
        for root in [a.path(), b.path(), c.path()] {
            std::fs::write(
                root.join("same.rs"),
                "fn needle() {} // semantic shared fact\n",
            )
            .unwrap();
        }
        let workspace = Workspace::from_prepared(vec![
            prepare(a.path(), true, "same-model"),
            prepare(b.path(), true, "same-model"),
            prepare(c.path(), false, "same-model"),
        ]);
        let result = call(
            &workspace,
            "find",
            json!({"query":"semantic shared fact","target":"semantic"}),
        );
        assert_eq!(result["success"], true);
        assert_eq!(
            result["data"]["semanticSelection"]["eligibleRootIds"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            result["data"]["semanticSelection"]["disabledRootIds"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(result["data"]["matches"].as_array().unwrap().len(), 2);
        assert_eq!(result["meta"]["degraded"], Value::Null);
    }
    #[test]
    fn warming_or_incompatible_enabled_roots_force_whole_query_fallback() {
        let _lexical = crate::lexical_test_guard();
        let a = tempdir();
        let b = tempdir();
        for root in [a.path(), b.path()] {
            std::fs::write(root.join("same.rs"), "fn needle() {}\n").unwrap();
        }
        let workspace = Workspace::from_prepared(vec![
            prepare(a.path(), true, "one-model"),
            prepare(b.path(), true, "another-model"),
        ]);
        let result = call(
            &workspace,
            "find",
            json!({"query":"needle","target":"semantic"}),
        );
        assert_eq!(result["success"], true);
        assert_eq!(result["data"]["route"]["tier"], "lexical");
        assert_eq!(
            result["data"]["semanticSelection"]["searchedRootIds"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        workspace.snapshot().roots[0]
            .state
            .semantic
            .set_status(crate::state::SemanticStatus::Warming);
        let result = call(
            &workspace,
            "find",
            json!({"query":"needle","target":"semantic"}),
        );
        assert_eq!(result["data"]["route"]["tier"], "lexical");
        assert_eq!(
            result["data"]["semanticSelection"]["searchedRootIds"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
    }
    #[test]
    fn semantic_owned_identity_and_global_route_survive_child_edits_and_pages() {
        let _lexical = crate::lexical_test_guard();
        let parent = tempdir();
        let child = parent.path().join("child");
        std::fs::create_dir(&child).unwrap();
        std::fs::write(parent.path().join("a.rs"), "fn needle() {}\n").unwrap();
        std::fs::write(parent.path().join("b.rs"), "fn unrelated() {}\n").unwrap();
        std::fs::write(child.join("child.rs"), "fn needle() {}\n").unwrap();
        let workspace = Workspace::from_prepared(vec![
            prepare(parent.path(), true, "same"),
            prepare(&child, true, "same"),
        ]);
        let id = workspace
            .snapshot()
            .roots
            .iter()
            .find(|entry| entry.state.paths.root == parent.path())
            .unwrap()
            .id
            .clone();
        let args = json!({"query":"needle","target":"semantic","scope":{"rootIds":[id]},"take":1});
        let before = call(&workspace, "find", args.clone());
        assert_eq!(before["data"]["route"]["tier"], "hybrid");
        std::fs::write(child.join("child.rs"), "fn changed_child() {}\n").unwrap();
        let after = call(&workspace, "find", args.clone());
        assert_eq!(
            before["meta"]["pageIdentity"],
            after["meta"]["pageIdentity"]
        );
        let mut later = args;
        later["skip"] = json!(1);
        let page = call(&workspace, "find", later);
        assert_eq!(page["data"]["matches"][0]["lexical"], false, "{page}");
        assert_eq!(page["data"]["route"]["tier"], "semantic", "{page}");
        assert_eq!(page["meta"]["pageIdentity"], before["meta"]["pageIdentity"]);
        assert!(
            page["data"]["matches"]
                .as_array()
                .unwrap()
                .iter()
                .all(|item| item["path"] != "child/child.rs")
        );
    }
    #[test]
    fn multi_root_semantic_intent_requests_idle_rewarm() {
        let _lexical = crate::lexical_test_guard();
        let a = tempdir();
        let b = tempdir();
        for root in [a.path(), b.path()] {
            std::fs::write(root.join("a.rs"), "fn needle() {}\n").unwrap();
        }
        let workspace = Workspace::from_prepared(vec![
            prepare(a.path(), true, "same"),
            prepare(b.path(), true, "same"),
        ]);
        let root = workspace.snapshot().roots[0].clone();
        root.state
            .semantic
            .set_status(crate::state::SemanticStatus::Idle);
        let result = call(
            &workspace,
            "find",
            json!({"query":"needle","target":"semantic"}),
        );
        assert_eq!(result["data"]["route"]["tier"], "lexical");
        assert!(root.state.semantic.take_rewarm_request());
        assert_eq!(
            result["data"]["coverage"]["roots"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
    }
    #[test]
    fn retired_roots_keep_admitted_readers_then_leave_the_registry() {
        let _lexical = crate::lexical_test_guard();
        let (_a, _b, workspace) = pair();
        let captured = workspace.snapshot();
        let removed = captured.roots[0].clone();
        workspace
            .unload_selected(Some(&json!([removed.id])))
            .unwrap();
        assert_eq!(workspace.retiring_count(), 1);
        assert!(removed.state.engine.fuzzy_available());
        drop(captured);
        let deadline = Instant::now() + Duration::from_secs(2);
        while workspace.retiring_count() != 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(workspace.retiring_count(), 0);
        assert!(!removed.state.engine.fuzzy_available());
    }
    #[test]
    fn policy_transitions_resize_the_shared_allowance() {
        let _lexical = crate::lexical_test_guard();
        let a = tempdir();
        let b = tempdir();
        let c = tempdir();
        for (root, load) in [(a.path(), "high"), (b.path(), "low"), (c.path(), "full")] {
            std::fs::create_dir_all(root.join(".glider/scout")).unwrap();
            std::fs::write(
                root.join(".glider/scout/config.toml"),
                format!("load = \"{load}\"\n"),
            )
            .unwrap();
        }
        let workspace = Workspace::from_prepared(vec![prepare(a.path(), false, "same")]);
        for (roots, add, expected) in [
            (vec![b.path()], false, scout_core::config::LoadLevel::Low),
            (vec![c.path()], true, scout_core::config::LoadLevel::High),
            (vec![c.path()], false, scout_core::config::LoadLevel::Full),
        ] {
            let requests = roots
                .into_iter()
                .map(|root| RootRequest {
                    root: root.to_path_buf(),
                    semantic: Some(Some(false)),
                })
                .collect();
            let transition = workspace.load_roots(requests, add, true).unwrap();
            assert_eq!(transition.set.policy.load, expected);
            assert_eq!(workspace.pool.capacity(), expected.workers());
        }
    }
    #[test]
    fn fuzzy_ranks_the_union_before_paging_and_retains_one_snapshot() {
        let _lexical = crate::lexical_test_guard();
        let a = tempdir();
        let b = tempdir();
        let (weak, strong) = if digest(a.path().as_os_str().as_encoded_bytes())
            < digest(b.path().as_os_str().as_encoded_bytes())
        {
            (a.path(), b.path())
        } else {
            (b.path(), a.path())
        };
        std::fs::write(weak.join("n_x_e_x_e_x_d_x_l_x_e.rs"), "fn weak() {}\n").unwrap();
        std::fs::write(strong.join("needle.rs"), "fn strong() {}\n").unwrap();
        let workspace = Workspace::from_prepared(vec![
            prepare(a.path(), false, "fake"),
            prepare(b.path(), false, "fake"),
        ]);
        let args = json!({"query":"needle","target":"files","match":"fuzzy","take":1});
        let first = call(&workspace, "find", args.clone());
        assert_eq!(first["success"], true);
        assert_eq!(first["data"]["matches"][0]["path"], "needle.rs");
        assert_eq!(
            first["data"]["matches"][0]["rootId"],
            workspace.snapshot().roots[1].id
        );
        assert_eq!(first["data"]["paging"]["total"], 2);
        let token = first["data"]["continuationToken"]
            .as_str()
            .unwrap()
            .to_string();
        let identity = first["meta"]["pageIdentity"].clone();
        std::fs::remove_file(weak.join("n_x_e_x_e_x_d_x_l_x_e.rs")).unwrap();
        workspace
            .load_roots(
                vec![RootRequest {
                    root: strong.to_path_buf(),
                    semantic: None,
                }],
                true,
                true,
            )
            .unwrap();
        let mut next = args;
        next["continuationToken"] = json!(token);
        let later = call(&workspace, "find", next);
        assert_eq!(later["meta"]["pageIdentity"], identity);
        assert_eq!(
            later["data"]["matches"][0]["path"],
            "n_x_e_x_e_x_d_x_l_x_e.rs"
        );
    }
    #[test]
    fn nested_fuzzy_and_semantic_coverage_follow_ownership() {
        let _lexical = crate::lexical_test_guard();
        let parent = tempdir();
        let child = parent.path().join("child");
        std::fs::create_dir(&child).unwrap();
        std::fs::write(
            parent.path().join("needle-parent.rs"),
            "fn needle_parent() {}\n",
        )
        .unwrap();
        std::fs::write(child.join("needle-child.rs"), "fn needle_child() {}\n").unwrap();
        let workspace = Workspace::from_prepared(vec![
            prepare(parent.path(), true, "same"),
            prepare(&child, false, "same"),
        ]);
        let set = workspace.snapshot();
        let parent_id = set
            .roots
            .iter()
            .find(|entry| entry.state.paths.root == parent.path())
            .unwrap()
            .id
            .clone();
        let child_id = set
            .roots
            .iter()
            .find(|entry| entry.state.paths.root == child)
            .unwrap()
            .id
            .clone();
        drop(set);
        for target in ["files", "content"] {
            let result = call(
                &workspace,
                "find",
                json!({"query":"needle","target":target,"match":"fuzzy"}),
            );
            let matches = result["data"]["matches"].as_array().unwrap();
            assert_eq!(matches.len(), 2, "{result}");
            assert!(
                matches
                    .iter()
                    .all(|item| item["path"] != "child/needle-child.rs")
            );
            assert!(matches.iter().any(|item| item["rootId"] == child_id));
        }
        let result = call(
            &workspace,
            "find",
            json!({"query":"needle","target":"semantic"}),
        );
        assert_eq!(
            result["data"]["semanticSelection"]["searchedRootIds"],
            json!([parent_id])
        );
        assert!(
            result["data"]["matches"]
                .as_array()
                .unwrap()
                .iter()
                .all(|item| item["path"] != "child/needle-child.rs")
        );
    }
    #[test]
    fn selected_sync_reports_deadline_and_retains_a_failed_full_walk() {
        let _lexical = crate::lexical_test_guard();
        let (_a, _b, workspace) = pair();
        let set = workspace.snapshot();
        let root = &set.roots[0];
        let before = root.state.engine.files();
        std::fs::write(root.state.paths.root.join("new.rs"), "fn new_file() {}\n").unwrap();
        assert!(
            root.state
                .engine
                .refresh_files_deadline(Some(Instant::now() - Duration::from_millis(1)))
                .is_err()
        );
        assert_eq!(*root.state.engine.files(), *before);
        let result = call(&workspace, "sync", json!({"rootIds":[root.id],"full":true}));
        assert_eq!(result["data"]["roots"].as_array().unwrap().len(), 1);
        assert_eq!(result["data"]["complete"], true);
        assert!(root.state.engine.files().contains(&"new.rs".to_string()));
        assert!(
            tools::sync_deadline(
                &root.state,
                false,
                Some(Instant::now() - Duration::from_millis(1))
            )
            .is_err()
        );
    }

    #[test]
    fn semantic_deadline_refuses_an_old_union() {
        let _lexical = crate::lexical_test_guard();
        let a = tempdir();
        let b = tempdir();
        for root in [a.path(), b.path()] {
            std::fs::write(root.join("a.rs"), "fn old_value() {}\n").unwrap();
        }
        let workspace = Workspace::from_prepared(vec![
            prepare(a.path(), true, "same"),
            prepare(b.path(), true, "same"),
        ]);
        let set = workspace.snapshot();
        let args = json!({"query":"old_value","target":"semantic"})
            .as_object()
            .cloned();
        let params = tools::parse_find_params(&args).unwrap();
        let scope = ScopeFilter::build(&params).unwrap();
        std::fs::write(a.path().join("a.rs"), "fn new_value() {}\n").unwrap();
        assert!(
            semantic(
                &set,
                &set.roots,
                &scope,
                &params,
                Some(Instant::now() - Duration::from_millis(1))
            )
            .is_err()
        );
    }

    #[test]
    fn deadline_during_reconciliation_never_serves_a_stale_union() {
        let _lexical = crate::lexical_test_guard();
        struct Slow {
            inner: FakeEmbedder,
            slow: Arc<std::sync::atomic::AtomicBool>,
            documents: Arc<std::sync::atomic::AtomicUsize>,
        }
        impl scout_retrieval::Embedder for Slow {
            fn dim(&self) -> usize {
                self.inner.dim()
            }
            fn embed_documents(&self, texts: &[String]) -> scout_retrieval::Result<Vec<Vec<f32>>> {
                self.documents
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if self.slow.load(std::sync::atomic::Ordering::Acquire) {
                    std::thread::sleep(Duration::from_millis(100));
                }
                self.inner.embed_documents(texts)
            }
            fn embed_query(&self, query: &str) -> scout_retrieval::Result<Vec<f32>> {
                self.inner.embed_query(query)
            }
        }
        let a = tempdir();
        let b = tempdir();
        for root in [a.path(), b.path()] {
            std::fs::write(root.join("a.rs"), "fn original() {}\n").unwrap();
        }
        let first = prepare(a.path(), true, "same");
        let slow = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let documents = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let engine = scout_semantic::SemanticEngine::with_embedder(
            a.path(),
            &a.path().join(".slow-vectors"),
            Box::new(Slow {
                inner: FakeEmbedder::new(32),
                slow: slow.clone(),
                documents: documents.clone(),
            }),
            Box::new(LineWindowChunker::new(20, 0)),
            "same",
        );
        engine.reconcile(
            first.engine.files().as_slice(),
            &|| false,
            scout_core::pool::Work::Interactive,
        );
        engine.mark_warm();
        first.semantic.install(Arc::new(engine));
        first.semantic.mark_ready();
        let workspace = Workspace::from_prepared(vec![first, prepare(b.path(), true, "same")]);
        let count = documents.load(std::sync::atomic::Ordering::Relaxed);
        slow.store(true, std::sync::atomic::Ordering::Release);
        std::fs::write(a.path().join("a.rs"), "fn replacement() {}\n").unwrap();
        let set = workspace.snapshot();
        let args = json!({"query":"original","target":"semantic"})
            .as_object()
            .cloned();
        let params = tools::parse_find_params(&args).unwrap();
        let scope = ScopeFilter::build(&params).unwrap();
        let result = semantic(
            &set,
            &set.roots,
            &scope,
            &params,
            Some(Instant::now() + Duration::from_millis(50)),
        );
        assert!(
            documents.load(std::sync::atomic::Ordering::Relaxed) > count,
            "the deadline must expire during an actual embedding batch"
        );
        assert!(
            result.is_err(),
            "a canceled reconciliation must reject the complete union"
        );
    }
    #[test]
    fn boundary_resume_validates_completed_other_root_before_watcher_delivery() {
        let _lexical = crate::lexical_test_guard();
        let (_a, _b, workspace) = pair();
        let set = workspace.snapshot();
        let selected = set.roots.clone();
        let args = json!({"query":"needle","target":"content","match":"literal"})
            .as_object()
            .cloned();
        let params = tools::parse_find_params(&args).unwrap();
        let scope = ScopeFilter::build(&params).unwrap();
        let full = members(&set, &selected, &scope);
        let first = &selected[0];
        let second = &selected[1];
        let path = &full.iter().find(|(id, _)| id == &first.id).unwrap().1;
        let fingerprint = scout_core::scan::file_fingerprint(
            path,
            &scout_core::scan::read_scannable(&first.state.paths.root.join(path)),
        );
        let resume = Resume {
            key: query_key(&workspace, &set, &selected, &args),
            root_id: second.id.clone(),
            at: "same.rs".into(),
            membership: digest(json!(full).to_string()),
            prefixes: vec![(first.id.clone(), vec![fingerprint])],
        };
        let token = workspace.scan_cache.capture(resume).unwrap();
        drop(set);
        let result = call(
            &workspace,
            "find",
            json!({"query":"needle","target":"content","match":"literal","continuationToken":token}),
        );
        assert_eq!(result["success"], true);
        assert_eq!(result["data"]["paging"]["total"], 1);
        std::fs::write(
            first.state.paths.root.join(path),
            "fn needle() {} // disk edit before watcher\n",
        )
        .unwrap();
        let result = call(
            &workspace,
            "find",
            json!({"query":"needle","target":"content","match":"literal","continuationToken":token}),
        );
        assert_eq!(result["success"], false);
    }
}
