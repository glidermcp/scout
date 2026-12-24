//! Anonymous product telemetry client (wire schema v2, the telemetry service contract).
//!
//! Fire-and-forget by contract: never blocks, slows, or fails a tool call;
//! every network error is swallowed (failed batches go to the offline spool).
//! Dev builds bake no endpoint → the whole client is a no-op. Opt-out via
//! `--no-telemetry` or `DO_NOT_TRACK`.

pub mod install;
pub mod spool;

use crate::civil::{iso8601_utc, now_unix};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

/// Baked at release build time; absent/empty ⇒ telemetry hard-disabled.
pub const ENDPOINT: Option<&str> = option_env!("SCOUT_TELEMETRY_ENDPOINT");

const QUEUE_CAP: usize = 512;
const FLUSH_AT: usize = 50;
const FLUSH_BACKSTOP: Duration = Duration::from_secs(300);
const MAX_EVENTS_PER_POST: usize = 100;

type Poster = Box<dyn Fn(&str, &str) -> Result<(), String> + Send + Sync>;

pub fn duration_bucket(d: Duration) -> &'static str {
    let ms = d.as_millis();
    match ms {
        0..100 => "lt100ms",
        100..1_000 => "100ms-1s",
        1_000..10_000 => "1s-10s",
        10_000..60_000 => "10s-1m",
        60_000..300_000 => "1m-5m",
        _ => "gt5m",
    }
}

/// Order-of-magnitude bucket for a count.
///
/// Same reasoning as [`duration_bucket`]: the question is whether a repository
/// is a thousand files or fifty thousand, and an exact count is both unnecessary
/// for that and a small identifier of the repository it came from.
pub fn count_bucket(n: usize) -> &'static str {
    match n {
        0..100 => "lt100",
        100..1_000 => "100-1k",
        1_000..10_000 => "1k-10k",
        10_000..100_000 => "10k-100k",
        _ => "gt100k",
    }
}

/// One `find` call's route, for [`Telemetry::record_find_route`].
///
/// Every field is a closed enum or a bool: the strings come from `data.route`
/// and the flags from the envelope, so nothing here can carry a query, a path,
/// or a count. A struct rather than nine positional arguments because
/// `target`/`resolved_target` and `match_mode`/`resolved_match` are pairs of the
/// same alphabet and would be trivially transposable in a call.
pub struct FindRoute<'a> {
    /// What the caller asked for; `"auto"` when they named nothing.
    pub target: &'a str,
    /// What the router resolved it to.
    pub resolved_target: &'a str,
    /// What the caller asked for, marker or argument; `"auto"` when they named neither.
    pub match_mode: &'a str,
    /// What actually answered, after any runtime rewrite by the backend.
    pub resolved_match: &'a str,
    pub tier: &'a str,
    pub degraded: bool,
    pub exhaustive: bool,
    pub partial: bool,
    pub has_matches: bool,
    pub duration: Duration,
}

#[derive(Clone, Copy)]
pub enum Outcome {
    Success,
    Error,
    /// Reserved: B1 tools have soft budgets (partial results), not hard
    /// timeouts; emitted once cancellation/timeout semantics land.
    #[allow(dead_code)]
    Timeout,
    #[allow(dead_code)]
    Cancelled,
}

impl Outcome {
    fn as_str(self) -> &'static str {
        match self {
            Outcome::Success => "success",
            Outcome::Error => "error",
            Outcome::Timeout => "timeout",
            Outcome::Cancelled => "cancelled",
        }
    }
}

/// Shared with the feedback client, which honours the same `DO_NOT_TRACK` convention.
pub(crate) fn is_truthy(v: &str) -> bool {
    matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on")
}

/// The kill-switch spelling of `GLIDER_FEEDBACK=0`. An unset variable is not falsy: the switch
/// defaults to off, so the tool it guards defaults to on.
pub(crate) fn is_falsy(v: &str) -> bool {
    matches!(
        v.to_ascii_lowercase().as_str(),
        "0" | "false" | "no" | "off"
    )
}

fn env_truthy(name: &str) -> bool {
    std::env::var(name).map(|v| is_truthy(&v)).unwrap_or(false)
}

pub(crate) fn os_token() -> &'static str {
    if cfg!(target_os = "windows") {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else {
        "other"
    }
}

pub(crate) fn arch_token() -> &'static str {
    if cfg!(target_arch = "x86_64") {
        "x64"
    } else if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "other"
    }
}

struct Inner {
    endpoint: String,
    /// Envelope constants for this session.
    product_version: String,
    install_id: String,
    session_id: String,
    environment: &'static str, // "interactive" | "ci"
    mcp_client: Mutex<Option<String>>,
    queue: Mutex<VecDeque<Value>>,
    last_flush: Mutex<Instant>,
    flushing: AtomicBool,
    spool_path: PathBuf,
    poster: Poster,
}

/// The telemetry handle: cheap to clone, all methods no-ops when disabled.
#[derive(Clone)]
pub struct Telemetry {
    inner: Option<Arc<Inner>>,
    /// Whether telemetry is enabled (for `server_status.telemetry.enabled`).
    enabled: bool,
    /// Whether this process created the shared install id.
    pub first_run: bool,
}

impl Telemetry {
    /// Production init: baked endpoint, real HTTP poster, shared state under
    /// `~/.glidermcp`. `no_telemetry_flag` is the `--no-telemetry` CLI flag;
    /// the `DO_NOT_TRACK` env convention is honored here (and only here, so
    /// tests are hermetic against the environment).
    pub fn init(no_telemetry_flag: bool) -> Telemetry {
        let endpoint = ENDPOINT.map(str::to_string).filter(|e| !e.is_empty());
        let opted_out = no_telemetry_flag || env_truthy("DO_NOT_TRACK");
        Telemetry::init_with(endpoint, opted_out, install::glidermcp_dir(), http_poster())
    }

    /// The session id this process reports, so a feedback report links to its telemetry data.
    ///
    /// `None` when telemetry is disabled: there is then no telemetry to link to. Deliberately not
    /// `AppState.session`, which is `pid.nanos.root` for continuation tokens and not a GUID.
    pub fn session_id(&self) -> Option<String> {
        self.inner.as_ref().map(|i| i.session_id.clone())
    }

    /// Seam for tests: explicit endpoint/opt-out/state-dir/poster.
    pub fn init_with(
        endpoint: Option<String>,
        opted_out: bool,
        state_dir: Option<PathBuf>,
        poster: Poster,
    ) -> Telemetry {
        let (endpoint, dir) = match (endpoint, state_dir) {
            (Some(e), Some(d)) if !opted_out => (e, d),
            _ => {
                return Telemetry {
                    inner: None,
                    enabled: false,
                    first_run: false,
                };
            }
        };

        let (install_id, first_run) = install::read_or_create_install_id(&dir);
        install::print_pending_telemetry_notices(&dir);
        let environment = if env_truthy("CI") || std::env::var("GITHUB_ACTIONS").is_ok() {
            "ci"
        } else {
            "interactive"
        };

        let inner = Arc::new(Inner {
            endpoint,
            product_version: env!("CARGO_PKG_VERSION").to_string(),
            install_id,
            session_id: uuid::Uuid::new_v4().to_string(),
            environment,
            mcp_client: Mutex::new(None),
            queue: Mutex::new(VecDeque::new()),
            last_flush: Mutex::new(Instant::now()),
            flushing: AtomicBool::new(false),
            spool_path: dir.join("spool-scout.jsonl"),
            poster,
        });

        // Drain the offline spool in the background: each line is a full
        // envelope from a prior run, re-sent with its original context.
        let drain_ref = Arc::clone(&inner);
        std::thread::spawn(move || {
            for line in spool::drain(&drain_ref.spool_path) {
                if (drain_ref.poster)(&drain_ref.endpoint, &line).is_err() {
                    spool::append(&drain_ref.spool_path, &line);
                }
            }
        });

        // Interactive sessions get a 5-minute backstop flusher; CI posts only
        // on shutdown (≈1 request/job).
        if environment == "interactive" {
            let weak: Weak<Inner> = Arc::downgrade(&inner);
            std::thread::spawn(move || {
                loop {
                    std::thread::sleep(Duration::from_secs(30));
                    let Some(inner) = weak.upgrade() else { break };
                    let due = inner
                        .last_flush
                        .lock()
                        .map(|t| t.elapsed() >= FLUSH_BACKSTOP)
                        .unwrap_or(false);
                    let nonempty = inner.queue.lock().map(|q| !q.is_empty()).unwrap_or(false);
                    if due && nonempty {
                        flush(&inner);
                    }
                }
            });
        }

        Telemetry {
            inner: Some(inner),
            enabled: true,
            first_run,
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// Record the client name from the MCP initialize handshake, mapped to a
    /// known token or "other" (raw names can carry usernames/paths).
    pub fn set_mcp_client(&self, raw_name: &str) {
        let Some(inner) = &self.inner else { return };
        let known = [
            "claude", "cursor", "vscode", "windsurf", "cline", "zed", "codex", "gemini", "copilot",
        ];
        let lower = raw_name.to_ascii_lowercase();
        let token = known
            .iter()
            .find(|k| lower.contains(**k))
            .copied()
            .unwrap_or("other");
        if let Ok(mut slot) = inner.mcp_client.lock() {
            *slot = Some(token.to_string());
        }
    }

    pub fn record_server_started(&self) {
        let first_run = self.first_run;
        self.enqueue(json!({
            "type": "server_started", "ts": ts_now(),
            "transport": "stdio", "firstRun": first_run,
        }));
    }

    pub fn record_tool_call(
        &self,
        tool: &str,
        duration: Duration,
        outcome: Outcome,
        error_category: Option<&str>,
    ) {
        let mut e = json!({
            "type": "tool_call", "ts": ts_now(),
            "tool": tool, "durationBucket": duration_bucket(duration),
            "outcome": outcome.as_str(),
        });
        if let Some(cat) = error_category.map(sanitize_category) {
            e["errorCategory"] = Value::String(cat);
        }
        self.enqueue(e);
    }

    /// One completed semantic index build.
    ///
    /// `server_status` tells a caller about *its* repository; this is the other
    /// question — how the tier behaves on repositories we never see. Nothing
    /// collects that today, which `testing-practice.md` flags: no CI job runs a
    /// corpus or a benchmark, and every number in `semantic-performance.md`
    /// came from one machine and three repositories that happened to be at hand.
    /// A build cost that is fine at 342 files and hours at 47,000 is exactly the
    /// shape that only shows up in the wild.
    ///
    /// **Buckets only, and no paths.** The counts a diagnostic wants — which
    /// file cost the most, what a repository is called — are the ones that would
    /// identify it, and they are already available locally where they belong.
    ///
    /// The counts describe **what this run embedded**, not the store's size, and
    /// `cold` says whether it started from nothing. A restart that embeds three
    /// changed files is a real measurement of a different thing from a first
    /// build of 40,000, and one field keeps them apart instead of leaving a
    /// reader to infer it from the buckets.
    ///
    /// `worker_limit` is the pool's configured allowance, and the field is named
    /// for that. It is **not** the parallelism the build observed: `gather`
    /// leases from a pool shared with the lexical tier, so a concurrent query
    /// can leave a batch fewer workers, and different batches can differ. The
    /// allowance is the stable per-machine number a duration normalises against;
    /// momentary contention is noise a single scalar cannot carry honestly.
    ///
    /// The receiving worker must know this event type before a client emitting
    /// it ships: an event type it does not know is dropped, and an older worker
    /// still in the field rejects the whole batch it arrives in.
    pub fn record_index_build(
        &self,
        duration: Duration,
        report: &scout_semantic::BuildReport,
        cold: bool,
        worker_limit: usize,
    ) {
        // Coarse embedding-cache hit-rate (0..=10 deciles), or null when this
        // build embedded nothing (a warm restart consults the cache for no file).
        // This is the #532 acceptance signal — a worktree of an already-embedded
        // main should read near-1.0 — reported as a decile so it carries no
        // file-level detail.
        let cache_total = report.cache_hits + report.cache_misses;
        let cache_hit_decile = (cache_total > 0).then(|| report.cache_hits * 10 / cache_total);
        self.enqueue(json!({
            "type": "index_build", "ts": ts_now(),
            "durationBucket": duration_bucket(duration),
            "filesBucket": count_bucket(report.embedded_files),
            "chunksBucket": count_bucket(report.embedded_chunks),
            "cold": cold,
            "workerLimit": worker_limit,
            "cacheHitDecile": cache_hit_decile,
        }));
    }

    /// Which search route answered one `find` call.
    ///
    /// `record_tool_call` counts three tools, which says almost nothing about
    /// what scout is used *for*: `find` is one name over a lexical, structural,
    /// symbol-outline, and semantic surface. Whether anyone reaches the
    /// structural tier, whether semantic is opted into, and whether agents let
    /// `auto` route or pin a target are all invisible to a tool-name count, and
    /// they are what a decision about which tier to invest in turns on.
    ///
    /// **Requested and resolved are both carried because the gap between them is
    /// the measurement.** `auto` reliance only exists as a pair, and a route that
    /// answers with a mode the caller did not ask for is the shape of a real
    /// defect — an explicit strict `match` served silently by a ranked tier is
    /// one that reached the field (`scout-review.md`, finding 1).
    ///
    /// **Closed enums and bools only, and no counts.** `has_matches` is a bool
    /// rather than a match count for the same reason the buckets elsewhere are
    /// buckets: a count is a small fingerprint of the repository it came from,
    /// and the caller's own `data.coverage` already answers that locally.
    ///
    /// The receiving worker must know this event type before a client emitting
    /// it ships — an event type it does not know is dropped, so the measurement
    /// is silently lost until the worker deploys. A bad *value* is the harsher
    /// failure: a known type with an unlisted value rejects the whole batch and
    /// takes the `tool_call` and `error` events travelling beside it. That is
    /// what `find_route_vocabulary_matches_the_ingest_worker` guards.
    pub fn record_find_route(&self, r: FindRoute<'_>) {
        self.enqueue(json!({
            "type": "find_route", "ts": ts_now(),
            "target": r.target, "resolvedTarget": r.resolved_target,
            "match": r.match_mode, "resolvedMatch": r.resolved_match,
            "tier": r.tier,
            "degraded": r.degraded,
            "exhaustive": r.exhaustive,
            "partial": r.partial,
            "hasMatches": r.has_matches,
            "durationBucket": duration_bucket(r.duration),
        }));
    }

    /// One `send_feedback` report whose id may exist on the server.
    ///
    /// The reportId is shown to the user and posted on the report's public
    /// GitHub issue. This event joins it to the envelope's installId/sessionId,
    /// so a report can be traced back to its session from the logs alone —
    /// without the reportId→session mapping that otherwise lives only in the
    /// feedback datastore. It carries **only** the id: the report's text never
    /// reaches telemetry, and the id is a random GUID that names nothing about
    /// the user.
    ///
    /// The receiving worker must know this event type before a client emitting
    /// it ships — an event type it does not know is dropped, so the trace is
    /// silently lost until the worker deploys. A malformed *value* is the harsher
    /// failure: the worker validates `reportId` against a GUID pattern and rejects
    /// the whole batch on a known type with a bad field, taking the events beside
    /// it. `envelope_matches_ingest_validator` pins the exact wire shape, and the
    /// id itself is a `uuid::Uuid::new_v4` (`feedback::Feedback::send`), so it is
    /// always GUID-shaped.
    pub fn record_feedback_submitted(&self, report_id: &str) {
        self.enqueue(json!({
            "type": "feedback_submitted", "ts": ts_now(),
            "reportId": report_id,
        }));
    }

    /// Error fingerprint. B1 emits no stack frames (no unwinding introspection
    /// yet); the hash is computed over the category alone, matching the
    /// worker's `sha256(category + "\n" + frames.join("\n"))` with no frames.
    pub fn record_error(&self, category: &str, source: &str) {
        use sha2::{Digest as _, Sha256};
        let category = sanitize_category(category);
        let hash = hex::encode(Sha256::digest(format!("{category}\n")));
        self.enqueue(json!({
            "type": "error", "ts": ts_now(),
            "category": category, "source": source,
            "frames": [], "stackHash": hash,
        }));
    }

    fn enqueue(&self, event: Value) {
        let Some(inner) = &self.inner else { return };
        let should_flush = {
            let Ok(mut q) = inner.queue.lock() else {
                return;
            };
            if q.len() >= QUEUE_CAP {
                q.pop_front(); // drop-oldest
            }
            q.push_back(event);
            inner.environment == "interactive" && q.len() >= FLUSH_AT
        };
        if should_flush {
            flush(inner);
        }
    }

    /// Shutdown flush: drain and send **synchronously** so nothing is lost
    /// when the process exits immediately after (the CI path flushes only on
    /// shutdown). Blocks up to the poster's timeout; failures spool.
    pub fn flush_and_shutdown(&self) {
        if let Some(inner) = &self.inner {
            // Give any in-flight async flush a brief moment to finish, then
            // drain whatever remains and send it inline before returning.
            for _ in 0..50 {
                if !inner.flushing.load(Ordering::SeqCst) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            let drained = drain_queue(inner);
            send_batch(inner, drained);
        }
    }
}

fn sanitize_category(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '.')
        .take(64)
        .collect();
    if cleaned.is_empty() {
        "Unknown".to_string()
    } else {
        cleaned
    }
}

fn ts_now() -> String {
    let (secs, millis) = now_unix();
    iso8601_utc(secs, millis)
}

fn envelope(inner: &Inner, events: &[Value]) -> String {
    let mut env = json!({
        "schema": spool::SCHEMA_VERSION,
        "product": "scout",
        "productVersion": inner.product_version,
        "installId": inner.install_id,
        "sessionId": inner.session_id,
        "os": os_token(),
        "arch": arch_token(),
        "runtime": "native",
        "environment": inner.environment,
        "events": events,
    });
    if let Ok(slot) = inner.mcp_client.lock()
        && let Some(client) = slot.as_ref()
    {
        env["mcpClient"] = Value::String(client.clone());
    }
    env.to_string()
}

fn drain_queue(inner: &Inner) -> Vec<Value> {
    match inner.queue.lock() {
        Ok(mut q) => q.drain(..).collect(),
        Err(_) => Vec::new(),
    }
}

/// Post the drained events in ≤100-event batches; spool any that fail to
/// send. Runs on whatever thread calls it.
fn send_batch(inner: &Inner, drained: Vec<Value>) {
    for chunk in drained.chunks(MAX_EVENTS_PER_POST) {
        let body = envelope(inner, chunk);
        if (inner.poster)(&inner.endpoint, &body).is_err() {
            spool::append(&inner.spool_path, &body);
        }
    }
}

/// Non-shutdown flush: never block a tool call on the network, so the send
/// runs on a detached thread. One flusher at a time.
fn flush(inner: &Arc<Inner>) {
    if inner.flushing.swap(true, Ordering::SeqCst) {
        return;
    }
    let drained = drain_queue(inner);
    if let Ok(mut t) = inner.last_flush.lock() {
        *t = Instant::now();
    }
    let posted = Arc::clone(inner);
    std::thread::spawn(move || {
        send_batch(&posted, drained);
        posted.flushing.store(false, Ordering::SeqCst);
    });
}

fn http_poster() -> Poster {
    Box::new(|endpoint: &str, body: &str| {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(5)))
            .build()
            .into();
        agent
            .post(endpoint)
            .header("content-type", "application/json")
            .send(body)
            .map(|_| ())
            .map_err(|e| e.to_string())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn counting_poster(counter: Arc<AtomicUsize>, bodies: Arc<Mutex<Vec<String>>>) -> Poster {
        Box::new(move |_endpoint, body| {
            counter.fetch_add(1, Ordering::SeqCst);
            bodies.lock().unwrap().push(body.to_string());
            Ok(())
        })
    }

    fn test_telemetry(posts: Arc<AtomicUsize>, bodies: Arc<Mutex<Vec<String>>>) -> Telemetry {
        let dir = tempfile::tempdir().unwrap();
        let t = Telemetry::init_with(
            Some("http://localhost/test".into()),
            false,
            Some(dir.path().to_path_buf()),
            counting_poster(posts, bodies),
        );
        std::mem::forget(dir); // keep the temp dir alive for the test process
        t
    }

    #[test]
    fn count_bucket_matches_the_ingest_worker_vocabulary() {
        // The lockstep guard. the ingest service's schema validates
        // `filesBucket`/`chunksBucket` against INDEX_COUNT_BUCKETS, and a bucket
        // string this side emits but that side does not list is not a partial
        // loss — the worker rejects the event, and an older worker rejects the
        // whole batch it travelled in. That is how this shipped the first time:
        // the worker's two existing count vocabularies (`'0' | '1' | '2-5' | …`
        // for projects, `'lt100' | '100-1k' | '1k-5k' | …` for documents) share
        // no complete set of values with these, so nothing here would have
        // validated. Change one side, change the other.
        const INDEX_COUNT_BUCKETS: [&str; 5] = ["lt100", "100-1k", "1k-10k", "10k-100k", "gt100k"];
        for n in [
            0usize, 99, 100, 999, 1_000, 9_999, 10_000, 99_999, 100_000, 5_000_000,
        ] {
            let bucket = count_bucket(n);
            assert!(
                INDEX_COUNT_BUCKETS.contains(&bucket),
                "count_bucket({n}) = {bucket:?} is not in the worker's INDEX_COUNT_BUCKETS"
            );
        }
        // And every listed bucket is reachable, so the worker lists nothing dead.
        let emitted: Vec<&str> = [0usize, 100, 1_000, 10_000, 100_000]
            .iter()
            .map(|&n| count_bucket(n))
            .collect();
        assert_eq!(emitted, INDEX_COUNT_BUCKETS, "boundaries drifted");
    }

    // Mirrored from the ingest service's schema. Change one side,
    // change the other.
    const FIND_TARGETS: [&str; 6] = [
        "auto",
        "files",
        "content",
        "symbols",
        "structural",
        "semantic",
    ];
    const FIND_RESOLVED_TARGETS: [&str; 5] =
        ["files", "content", "symbols", "structural", "semantic"];
    const FIND_MATCHES: [&str; 5] = ["auto", "fuzzy", "literal", "regex", "word"];
    const FIND_RESOLVED_MATCHES: [&str; 7] = [
        "fuzzy",
        "literal",
        "regex",
        "word",
        "symbols",
        "structural",
        "semantic",
    ];
    const FIND_TIERS: [&str; 5] = ["lexical", "structural", "treesitter", "semantic", "hybrid"];

    #[test]
    fn find_route_vocabulary_matches_the_ingest_worker() {
        // The lockstep guard for `find_route`, and the strictest of the three
        // because its failure is the worst: an unlisted *value* is not a dropped
        // event like an unlisted event type — the worker rejects the whole batch,
        // so one drifted route string also discards the `tool_call` and `error`
        // events that travelled with it.
        //
        // So this checks the assignment sites, not a hand-written sample of them.

        // 1. The requested target is pinned by construction: `enum_arg` rejects anything
        //    outside these, so `params.target` can hold nothing else. The requested *match*
        //    is not, because a `/re/` or "quoted" marker outranks the argument and the event
        //    reports `plan.requested_match` — step 2 drives that over the whole input space.
        assert_eq!(crate::tools::TARGETS, FIND_TARGETS, "requested targets");
        assert_eq!(crate::tools::MATCH_MODES, FIND_MATCHES, "requested matches");

        // 2. The resolved side comes from the real router, driven across its
        //    whole input space rather than asserted from a list that can drift.
        //    The queries cover every shape `auto` branches on: identifier,
        //    path-like, natural language, metavariable pattern, and both forced
        //    markers.
        let queries = [
            "handle_request",
            "src/main.rs",
            "how does the watcher decide to debounce",
            "fn $NAME($$$ARGS)",
            "\"quoted\"",
            "/re.*x/",
        ];
        for target in FIND_TARGETS {
            for match_mode in FIND_MATCHES {
                for query in queries {
                    for semantic_available in [false, true] {
                        let params = crate::router::FindParams {
                            query: query.to_string(),
                            target: target.to_string(),
                            match_mode: match_mode.to_string(),
                            case: "auto".into(),
                            path_prefix: None,
                            globs: vec![],
                            languages: vec![],
                            skip: 0,
                            take: 50,
                            max_preview_chars: 200,
                            path_style_absolute: false,
                            continuation_token: None,
                        };
                        let plan = crate::router::resolve(&params, semantic_available);
                        let case = format!("{target}/{match_mode}/{query}/{semantic_available}");
                        // The emitted `match` is what the caller asked for, and a marker in
                        // the query is a request that beats the argument. So it is the
                        // router's value, not `params.match_mode`, that has to stay inside
                        // the worker's enum.
                        assert!(
                            FIND_MATCHES.contains(&plan.requested_match.unwrap_or("auto")),
                            "requested_match {:?} ({case}) is not in the worker's FIND_MATCHES",
                            plan.requested_match
                        );
                        assert!(
                            FIND_RESOLVED_TARGETS.contains(&plan.route_target),
                            "route_target {:?} ({case}) is not in the worker's FIND_RESOLVED_TARGETS",
                            plan.route_target
                        );
                        assert!(
                            FIND_RESOLVED_MATCHES.contains(&plan.route_match),
                            "route_match {:?} ({case}) is not in the worker's FIND_RESOLVED_MATCHES",
                            plan.route_match
                        );
                        assert!(
                            FIND_TIERS.contains(&plan.route_tier),
                            "route_tier {:?} ({case}) is not in the worker's FIND_TIERS",
                            plan.route_tier
                        );
                    }
                }
            }
        }

        // 3. The router is only the floor: `find` rewrites the match and upgrades
        //    the tier at runtime, when a backend answers or degrades. Those
        //    assignments are not reachable from `resolve`, so read them out of the
        //    source instead — a new tier added there (an `lsp` route, say) then
        //    fails here rather than in the field, which no sample-based test can
        //    do. The count guard fails loudly if the assignment shape ever changes
        //    and this stops matching anything.
        let src = include_str!("../tools.rs");
        let assignments = |name: &str| -> Vec<String> {
            src.match_indices(&format!("{name} = \""))
                .filter_map(|(at, m)| {
                    let rest = &src[at + m.len()..];
                    rest.find('"').map(|end| rest[..end].to_string())
                })
                .collect()
        };
        let tiers = assignments("route_tier");
        let matches = assignments("route_match");
        assert!(
            tiers.len() >= 4 && matches.len() >= 2,
            "the route assignment shape in tools.rs changed; this guard stopped reading it \
             (found tiers {tiers:?}, matches {matches:?})"
        );
        for tier in &tiers {
            assert!(
                FIND_TIERS.contains(&tier.as_str()),
                "tools.rs assigns route_tier = {tier:?}, which the worker's FIND_TIERS omits"
            );
        }
        for m in &matches {
            assert!(
                FIND_RESOLVED_MATCHES.contains(&m.as_str()),
                "tools.rs assigns route_match = {m:?}, which the worker's \
                 FIND_RESOLVED_MATCHES omits"
            );
        }
    }

    #[test]
    fn find_route_event_carries_only_the_route() {
        let posts = Arc::new(AtomicUsize::new(0));
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let t = test_telemetry(Arc::clone(&posts), Arc::clone(&bodies));
        t.record_find_route(FindRoute {
            target: "auto",
            resolved_target: "semantic",
            match_mode: "auto",
            resolved_match: "fuzzy",
            tier: "lexical",
            degraded: true,
            exhaustive: false,
            partial: false,
            has_matches: true,
            duration: Duration::from_millis(150),
        });
        t.flush_and_shutdown();
        for _ in 0..50 {
            if posts.load(Ordering::SeqCst) > 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let bodies = bodies.lock().unwrap();
        let v: Value = serde_json::from_str(&bodies[0]).unwrap();
        let e = &v["events"][0];
        assert_eq!(e["type"], "find_route");
        assert_eq!(e["target"], "auto");
        assert_eq!(e["resolvedTarget"], "semantic");
        assert_eq!(e["match"], "auto");
        assert_eq!(e["resolvedMatch"], "fuzzy");
        assert_eq!(e["degraded"], true);
        assert_eq!(e["exhaustive"], false);
        assert_eq!(e["hasMatches"], true);
        assert_eq!(e["durationBucket"], "100ms-1s");
        // The whole event is the ten fields plus type/ts: nothing that could
        // carry a query, a path, or a count can have crept in beside them.
        assert_eq!(e.as_object().unwrap().len(), 12, "unexpected field: {e}");
    }

    #[test]
    fn duration_bucket_matches_the_ingest_worker_vocabulary() {
        const DURATION_BUCKETS: [&str; 6] =
            ["lt100ms", "100ms-1s", "1s-10s", "10s-1m", "1m-5m", "gt5m"];
        let emitted: Vec<&str> = [0u64, 100, 1_000, 10_000, 60_000, 300_000]
            .iter()
            .map(|&ms| duration_bucket(Duration::from_millis(ms)))
            .collect();
        assert_eq!(emitted, DURATION_BUCKETS, "boundaries drifted");
    }

    #[test]
    fn do_not_track_flag_produces_zero_requests() {
        let posts = Arc::new(AtomicUsize::new(0));
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let t = Telemetry::init_with(
            Some("http://localhost/test".into()),
            true, // --no-telemetry
            Some(tempfile::tempdir().unwrap().path().to_path_buf()),
            counting_poster(Arc::clone(&posts), bodies),
        );
        assert!(!t.enabled());
        t.record_server_started();
        t.record_tool_call("find", Duration::from_millis(5), Outcome::Success, None);
        t.flush_and_shutdown();
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(posts.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn shutdown_flush_posts_synchronously() {
        // The CI path flushes only on shutdown; the post must complete before
        // flush_and_shutdown returns, or a short-lived process loses events.
        let posts = Arc::new(AtomicUsize::new(0));
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let t = test_telemetry(Arc::clone(&posts), bodies);
        t.record_server_started();
        t.record_tool_call("find", Duration::from_millis(5), Outcome::Success, None);
        assert_eq!(
            posts.load(Ordering::SeqCst),
            0,
            "nothing posted before shutdown"
        );
        t.flush_and_shutdown();
        // No sleep: the send happened inline on this thread.
        assert_eq!(
            posts.load(Ordering::SeqCst),
            1,
            "shutdown posted synchronously"
        );
    }

    #[test]
    fn no_endpoint_means_disabled() {
        let t = Telemetry::init_with(
            None,
            false,
            Some(std::env::temp_dir()),
            Box::new(|_, _| Ok(())),
        );
        assert!(!t.enabled());
    }

    #[test]
    fn queue_drops_oldest_at_cap() {
        let posts = Arc::new(AtomicUsize::new(0));
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let t = test_telemetry(posts, bodies);
        // CI-mode style: suppress auto-flush by exceeding cap in one burst is
        // not possible (interactive flushes at 50); use error events which
        // flush too — instead verify the cap arithmetic directly.
        let inner = t.inner.as_ref().unwrap();
        {
            let mut q = inner.queue.lock().unwrap();
            for i in 0..(QUEUE_CAP + 10) {
                if q.len() >= QUEUE_CAP {
                    q.pop_front();
                }
                q.push_back(json!({"i": i}));
            }
            assert_eq!(q.len(), QUEUE_CAP);
            assert_eq!(q.front().unwrap()["i"], 10, "oldest dropped");
        }
    }

    #[test]
    fn envelope_matches_ingest_validator() {
        let posts = Arc::new(AtomicUsize::new(0));
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let t = test_telemetry(Arc::clone(&posts), Arc::clone(&bodies));
        t.record_server_started();
        t.record_tool_call(
            "find",
            Duration::from_millis(150),
            Outcome::Error,
            Some("IoError"),
        );
        t.record_error("PanicCaught", "tool:find");
        t.record_feedback_submitted("11111111-2222-4333-8444-555555555555");
        t.flush_and_shutdown();
        // flush posts on a detached thread; wait briefly.
        for _ in 0..50 {
            if posts.load(Ordering::SeqCst) > 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let bodies = bodies.lock().unwrap();
        assert_eq!(bodies.len(), 1, "one batch expected");
        let v: Value = serde_json::from_str(&bodies[0]).unwrap();
        // Mirror the ingest worker's checks (the ingest service's schema).
        assert_eq!(v["schema"], 2);
        assert_eq!(v["product"], "scout");
        assert_eq!(v["runtime"], "native");
        assert!(["windows", "macos", "linux", "other"].contains(&v["os"].as_str().unwrap()));
        assert!(["x64", "arm64", "other"].contains(&v["arch"].as_str().unwrap()));
        let guid_ok = |s: &str| s.len() == 36 && s.split('-').count() == 5;
        assert!(guid_ok(v["installId"].as_str().unwrap()));
        assert!(guid_ok(v["sessionId"].as_str().unwrap()));
        let events = v["events"].as_array().unwrap();
        assert_eq!(events.len(), 4);
        assert_eq!(events[0]["type"], "server_started");
        assert_eq!(events[0]["transport"], "stdio");
        assert_eq!(events[1]["durationBucket"], "100ms-1s");
        assert_eq!(events[1]["outcome"], "error");
        assert_eq!(events[1]["errorCategory"], "IoError");
        assert_eq!(events[2]["source"], "tool:find");
        let hash = events[2]["stackHash"].as_str().unwrap();
        assert_eq!(hash.len(), 64);
        assert!(
            hash.chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        );
        // The feedback_submitted event carries only the reportId (plus type/ts). The worker
        // validates that id against REPORT_ID_RE and rejects the whole batch on a bad one, so it
        // must be 8-4-4-4-12 hex - a stricter check than the loose guid_ok above.
        assert_eq!(events[3]["type"], "feedback_submitted");
        assert_eq!(
            events[3].as_object().unwrap().len(),
            3,
            "only type/ts/reportId"
        );
        let report_id = events[3]["reportId"].as_str().unwrap();
        let groups: Vec<&str> = report_id.split('-').collect();
        assert_eq!(
            groups.iter().map(|g| g.len()).collect::<Vec<_>>(),
            vec![8, 4, 4, 4, 12],
            "reportId must match the worker's REPORT_ID_RE shape"
        );
        assert!(
            report_id.chars().all(|c| c == '-' || c.is_ascii_hexdigit()),
            "reportId must be hex and dashes only"
        );
        for e in events {
            let ts = e["ts"].as_str().unwrap();
            assert!(
                ts.len() <= 40
                    && ts
                        .chars()
                        .all(|c| c.is_ascii_digit() || "TZ:.+-".contains(c))
            );
        }
    }

    #[test]
    fn duration_bucket_edges() {
        assert_eq!(duration_bucket(Duration::from_millis(99)), "lt100ms");
        assert_eq!(duration_bucket(Duration::from_millis(100)), "100ms-1s");
        assert_eq!(duration_bucket(Duration::from_millis(999)), "100ms-1s");
        assert_eq!(duration_bucket(Duration::from_secs(1)), "1s-10s");
        assert_eq!(duration_bucket(Duration::from_secs(59)), "10s-1m");
        assert_eq!(duration_bucket(Duration::from_secs(299)), "1m-5m");
        assert_eq!(duration_bucket(Duration::from_secs(301)), "gt5m");
    }

    #[test]
    fn category_sanitizer_strips_messages() {
        assert_eq!(sanitize_category("Io.Error"), "Io.Error");
        assert_eq!(
            sanitize_category("weird kind: /path/leak!"),
            "weirdkindpathleak"
        );
        assert_eq!(sanitize_category(""), "Unknown");
        assert!(sanitize_category(&"x".repeat(100)).len() <= 64);
    }
}
