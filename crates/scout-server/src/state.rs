//! Process-wide state: workspace root, config, storage layout, the freshness
//! gate + watcher, the lexical engine, telemetry, and sibling detection.

use crate::flusher::BackgroundFlusher;
use crate::siblings::{self, Siblings};
use crate::telemetry::Telemetry;
use crate::warmer::SemanticWarmer;
use scout_core::config::ScoutConfig;
use scout_core::gate::FreshnessGate;
use scout_core::git_exclude::ExcludeOutcome;
use scout_core::storage::ScoutPaths;
use scout_core::watcher::WorkspaceWatcher;
use scout_lexical::LexicalEngine;
use scout_semantic::{BuildProgress, SemanticEngine};
use serde_json::json;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, RwLock};
use std::time::Instant;

/// A process-wide monotonic base for the semantic tier's idle clock. Idle time is
/// stored as milliseconds since this instant, so a lock-free `AtomicU64` can carry
/// the last-query stamp that the warmer compares against the eviction threshold.
static SLOT_CLOCK: LazyLock<Instant> = LazyLock::new(Instant::now);

fn now_ms() -> u64 {
    SLOT_CLOCK.elapsed().as_millis() as u64
}

/// Monotonic workspace generation. Starts at 1 (the initial load), and every
/// runtime repoint (`load`) or `unload` bumps it. It rides in every tool
/// response's `meta.generation`, so a caller sharing one server across sessions
/// (or across a worktree repoint) can tell that the index it just queried is a
/// different workspace than the one it queried before — the minimum guard
/// against a silently repointed index answering under the old root's label.
static WORKSPACE_GENERATION: AtomicU64 = AtomicU64::new(1);

/// The current workspace generation, for the response envelope.
pub fn current_generation() -> u64 {
    WORKSPACE_GENERATION.load(Ordering::Relaxed)
}

/// Publish the generation for a completed repoint or unload. `Workspace`
/// serializes lifecycle transitions on its build lock, so the caller computes the
/// next value as `current_generation() + 1` and stores it here inside the same
/// write-lock section that installs (or clears) the state — the store and the
/// state swap then land together, so a reader that sees no state can never read a
/// generation a not-yet-installed load already advanced.
pub fn set_generation(value: u64) {
    WORKSPACE_GENERATION.store(value, Ordering::Relaxed);
}

/// What `server_status` reports for the semantic tier, and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SemanticStatus {
    /// `semantic.enabled = false` — off by config.
    Disabled,
    /// Downloading and verifying the embedding model (one time, per user).
    Provisioning,
    /// Model on disk, loading it into candle.
    Loading,
    /// Model loaded, index still being built. Deliberately *not* available: an
    /// index covering a fraction of the workspace would answer natural-language
    /// queries by silently omitting most of the repo, which is worse than the
    /// lexical answer it would have given. Hit on first run and again after a
    /// model or chunker change discards the store.
    Warming,
    /// Serving semantic queries.
    Ready,
    /// Evicted after an idle period: the in-RAM index and the embedding
    /// model it held were dropped to free memory, and the on-disk store kept. The
    /// next semantic query re-warms it from that store, embed-free. Enabled by
    /// config, just not resident — distinct from `Disabled` and from a failure.
    Idle,
    /// Enabled but unusable; the string is the reason.
    Unavailable(String),
}

impl SemanticStatus {
    /// The `reason` `server_status` shows when the tier is not available.
    pub fn reason(&self) -> Option<String> {
        match self {
            SemanticStatus::Ready => None,
            // Names the way *in*, because the tier is off by default: a caller
            // who sees `available: false` needs to know how to enable it, not
            // which switch left it alone.
            SemanticStatus::Disabled => Some(
                "turned off (the default; pass --semantic or set semantic.enabled = true to enable)"
                    .to_string(),
            ),
            SemanticStatus::Provisioning => {
                Some("downloading the embedding model (one-time setup)".to_string())
            }
            SemanticStatus::Loading => Some("loading the embedding model".to_string()),
            SemanticStatus::Warming => Some("building the semantic index".to_string()),
            SemanticStatus::Idle => {
                Some("evicted after idle; re-warms on the next semantic query".to_string())
            }
            SemanticStatus::Unavailable(reason) => Some(reason.clone()),
        }
    }

    /// The four-state machine the inline `find` signal and `server_status` expose:
    /// `disabled | building | ready | degraded`. The finer bring-up phases
    /// collapse into `building`; the free-text [`reason`](Self::reason) still names
    /// the sub-phase for a human.
    pub fn inline_state(&self) -> &'static str {
        match self {
            SemanticStatus::Disabled => "disabled",
            // `Idle` maps to `building` to stay within the four-state contract
            // (#533/#544): a requested-semantic `find` starts the re-warm, so
            // "building" is true by the time the response is read, and the free-text
            // `reason` distinguishes an idle-evicted tier from a fresh cold build.
            SemanticStatus::Provisioning
            | SemanticStatus::Loading
            | SemanticStatus::Warming
            | SemanticStatus::Idle => "building",
            SemanticStatus::Ready => "ready",
            SemanticStatus::Unavailable(_) => "degraded",
        }
    }
}

/// The prior embedding rate, in on-disk file bytes per second, for an ETA before a
/// build has processed enough to measure its own throughput. 82 MB/h (MiB) is the
/// figure recorded on #533; it exists nowhere else in the tree. Once the build has
/// real progress the ETA switches to extrapolating this build's own observed rate.
const EMBED_PRIOR_BYTES_PER_SEC: f64 = 82.0 * 1024.0 * 1024.0 / 3600.0;

/// Bytes a build must have processed before its measured rate is trusted over the
/// prior — below this, a handful of files is too small a sample to extrapolate.
const ETA_SEED_BYTES: u64 = 1024 * 1024;

/// Build the structured `meta.semantic` object: `{ state, reason?,
/// percentComplete?, etaSeconds? }`. Percent and ETA are populated only while the
/// index is warming — the one phase with byte progress to measure. Provisioning and
/// loading report `building` with the sub-phase in `reason` and no numbers.
pub fn semantic_meta(
    status: &SemanticStatus,
    progress: Option<BuildProgress>,
) -> serde_json::Value {
    let mut obj = json!({ "state": status.inline_state() });
    if let Some(reason) = status.reason() {
        obj["reason"] = json!(reason);
    }
    if matches!(status, SemanticStatus::Warming)
        && let Some(p) = progress.filter(|p| p.total_bytes > 0)
    {
        let pct = (p.processed_bytes as f64 / p.total_bytes as f64 * 100.0).clamp(0.0, 100.0);
        // One decimal shows motion without implying precision the estimate lacks.
        obj["percentComplete"] = json!((pct * 10.0).round() / 10.0);
        if let Some(eta) = eta_seconds(&p) {
            obj["etaSeconds"] = json!(eta);
        }
    }
    obj
}

/// Seconds until the current build finishes, from on-disk file bytes. The prior
/// rate seeds it until the build has processed enough to measure its own; then it
/// is a wall-clock extrapolation of the observed processing rate, which
/// self-accounts for cache hits (fast) and cold embeds (slow) alike.
fn eta_seconds(p: &BuildProgress) -> Option<u64> {
    if p.total_bytes == 0 {
        return None;
    }
    let remaining = p.total_bytes.saturating_sub(p.processed_bytes);
    if remaining == 0 {
        return Some(0);
    }
    let elapsed = p.elapsed?.as_secs_f64();
    if p.processed_bytes < ETA_SEED_BYTES || elapsed < 1.0 {
        return Some((p.total_bytes as f64 / EMBED_PRIOR_BYTES_PER_SEC).ceil() as u64);
    }
    let secs = elapsed * remaining as f64 / p.processed_bytes as f64;
    Some(secs.ceil() as u64)
}

/// The semantic tier's runtime slot.
///
/// The tier can arrive **after** startup: when `semantic.enabled` is set but no
/// model is on disk, the bring-up thread downloads one and installs the engine
/// here when it is ready. Readers therefore look the engine up through
/// [`get`](Self::get) instead of capturing an `Option` once — a long-lived
/// holder like the background flusher would otherwise never see a late arrival.
/// A request may snapshot it once and use that snapshot throughout, so one
/// answer is internally consistent.
pub struct SemanticSlot {
    engine: RwLock<Option<Arc<SemanticEngine>>>,
    status: RwLock<SemanticStatus>,
    /// Paths drained from the gate that the tier has not seen yet.
    ///
    /// A drained batch is consumed — whoever drains it is the only one who will
    /// ever see those paths. So when a flush cannot apply them semantically
    /// (the tier is still provisioning, or the route is not semantic and we
    /// keep embedding off its latency path), they are parked here for the
    /// background flusher instead of being dropped.
    pending: Mutex<Vec<String>>,
    /// A full sync must survive a missing engine or an older warmer snapshot.
    pending_full_reconcile: AtomicBool,
    /// Milliseconds (since [`SLOT_CLOCK`]) of the last semantic query, for the idle
    /// timer. Survives an engine drop, so it lives on the slot, not the engine.
    last_query: AtomicU64,
    /// Set by a `find` that hit an evicted tier, read+cleared by the warmer, which
    /// then re-warms from disk. The one signal that turns `Idle` back into `Ready`.
    rewarm_requested: AtomicBool,
}

impl SemanticSlot {
    pub fn new(status: SemanticStatus) -> Self {
        SemanticSlot {
            engine: RwLock::new(None),
            status: RwLock::new(status),
            pending: Mutex::new(Vec::new()),
            pending_full_reconcile: AtomicBool::new(false),
            last_query: AtomicU64::new(now_ms()),
            rewarm_requested: AtomicBool::new(false),
        }
    }

    /// Stamp the tier as queried now, resetting the idle timer. Called when a
    /// semantic query is served and when one requests a re-warm.
    pub fn mark_queried(&self) {
        self.last_query.store(now_ms(), Ordering::Relaxed);
    }

    /// Milliseconds since the last semantic query, for the warmer's idle check.
    pub fn idle_ms(&self) -> u64 {
        now_ms().saturating_sub(self.last_query.load(Ordering::Relaxed))
    }

    /// A `find` that found the tier evicted asks the warmer to re-warm it, and
    /// counts as activity so the idle timer does not immediately evict it again.
    pub fn request_rewarm(&self) {
        self.rewarm_requested.store(true, Ordering::Relaxed);
        self.mark_queried();
    }

    /// The warmer consumes a pending re-warm request (once).
    pub fn take_rewarm_request(&self) -> bool {
        self.rewarm_requested.swap(false, Ordering::Relaxed)
    }

    /// Whether parking a drained batch for the tier can still pay off.
    ///
    /// True only while an engine may yet arrive — `Provisioning`/`Loading` are
    /// on their way to one, `Ready` has it. `Disabled` never will, and neither
    /// will `Unavailable`: the warmer sets it and returns, so nothing is left to
    /// drain the queue. Retaining there grew `pending` without bound on a
    /// long-lived server, one entry per watched change, forever — cheap to miss
    /// while the tier was opt-in, now the default path for every offline start.
    ///
    /// `Idle` is false too, and deliberately: an evicted tier has no engine
    /// to apply to, and a long idle under heavy edits would grow `pending` without
    /// bound. Re-warm runs a full-membership reconcile that re-checks every file, so
    /// nothing deferral would have carried is lost — it is caught by the rebuild.
    pub fn is_enabled(&self) -> bool {
        !matches!(
            self.status(),
            SemanticStatus::Disabled | SemanticStatus::Idle | SemanticStatus::Unavailable(_)
        )
    }

    /// Park paths for the next apply that can actually embed them.
    pub fn defer(&self, paths: &[String]) {
        // Enforced here, not only at the call sites: three of them decide
        // separately whether to keep a batch, and a queue nothing drains is a
        // leak that never surfaces as a failure — only as growth.
        if paths.is_empty() || !self.is_enabled() {
            return;
        }
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend_from_slice(paths);
    }

    pub(crate) fn require_full_reconcile(&self) {
        if self.is_enabled() {
            self.pending_full_reconcile.store(true, Ordering::Release);
        }
    }

    pub(crate) fn take_full_reconcile(&self) -> bool {
        self.pending_full_reconcile.swap(false, Ordering::AcqRel)
    }

    fn take_pending(&self) -> Vec<String> {
        std::mem::take(&mut *self.pending.lock().unwrap_or_else(|e| e.into_inner()))
    }

    fn clear_pending(&self) {
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// Evict the resident index after an idle period, freeing its RAM and the
    /// embedding model it holds; the on-disk store is kept for a cheap re-warm.
    ///
    /// Only a `Ready` tier is evicted, never mid-warm. The drop order is
    /// load-bearing (the reload-corruption lesson from #542): take the engine out of
    /// the slot **first**, so no new apply or search starts against it; mark the tier
    /// `Idle` and clear the deferred queue; then — on the reference we still hold —
    /// wait out any in-flight apply and persist the store before the last reference
    /// drops. A flusher apply that snapshotted the engine before we took it finishes
    /// under `quiesce_and_persist`'s lock, so the store is consistent on disk before
    /// a re-warm can re-open it. Returns whether it evicted.
    pub fn evict(&self) -> bool {
        if !matches!(self.status(), SemanticStatus::Ready) {
            return false;
        }
        let engine = self
            .engine
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        let Some(engine) = engine else {
            return false;
        };
        // Drop any stale re-warm request *before* `Idle` is observable, so a request
        // a query sets once it sees `Idle` survives. Clearing after would race
        // it away, leaving the tier idle until yet another query; clearing before is
        // safe because no query can observe `Idle` — and so call `request_rewarm` —
        // until the next line. A leftover flag would otherwise re-warm on the next
        // tick with no query, defeating reclamation.
        self.rewarm_requested.store(false, Ordering::Relaxed);
        self.set_status(SemanticStatus::Idle);
        self.clear_pending();
        engine.quiesce_and_persist();
        // `engine` drops here; the RAM frees once any in-flight query snapshot,
        // taken before we cleared the slot, releases its own `Arc`.
        true
    }

    /// The engine if one is installed — including while it is still warming, so
    /// incremental applies keep feeding it. Use [`ready`](Self::ready) to decide
    /// whether a *query* may be answered semantically.
    pub fn get(&self) -> Option<Arc<SemanticEngine>> {
        self.engine
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// The engine, but only once its index covers the workspace.
    ///
    /// The warmer publishes the engine before the cold build finishes, so that
    /// watcher events are not dropped during it. Routing must not follow: on a
    /// first run — and again whenever a model or chunker change discards the
    /// store — the index starts empty, and a semantic answer drawn from it would
    /// look like "no such code in this repo" while lexical search would have
    /// answered. Withholding it degrades those queries to lexical, with
    /// `server_status` naming the warm as the reason.
    pub fn ready(&self) -> Option<Arc<SemanticEngine>> {
        self.get()
            .filter(|e| matches!(self.status(), SemanticStatus::Ready) && !e.is_warming())
    }

    pub fn status(&self) -> SemanticStatus {
        self.status
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn set_status(&self, status: SemanticStatus) {
        *self.status.write().unwrap_or_else(|e| e.into_inner()) = status;
    }

    /// Publish a loaded engine so applies reach it. The reported status comes
    /// from the engine itself, so `server_status` and routing can never disagree:
    /// an engine that reloaded a populated store is `Ready` at once, while a cold
    /// one reports `Warming` until the warmer calls
    /// [`mark_ready`](Self::mark_ready) — see [`ready`](Self::ready).
    pub fn install(&self, engine: Arc<SemanticEngine>) {
        let cold = engine.is_warming();
        *self.engine.write().unwrap_or_else(|e| e.into_inner()) = Some(engine);
        self.set_status(if cold {
            SemanticStatus::Warming
        } else {
            SemanticStatus::Ready
        });
    }

    /// The cold build is done: the tier now answers queries.
    pub fn mark_ready(&self) {
        self.set_status(SemanticStatus::Ready);
    }
}

/// The freshness gate's apply, shared by the query path, `sync`, and the
/// background flusher: turn a drained batch into each tier's incremental update.
///
/// Returns whether **lexical membership** changed — the value the gate uses for
/// its revision rule. The semantic index is content-derived and updated as a
/// side effect (a content-only edit re-embeds but is membership-neutral), so it
/// deliberately does not drive `indexRevision`.
pub(crate) fn apply_lexical(engine: &LexicalEngine, paths: Vec<String>) -> bool {
    engine.apply_changes(paths)
}

/// Bring the semantic tier up to date for a batch the gate has already applied
/// lexically.
///
/// Deliberately called **after** the gate closure returns, with no gate lock
/// held: the gate serializes every flush on one lock, so embedding a large batch
/// inside the closure (a branch switch can drain thousands of paths) would stall
/// every other query's freshness flush behind minutes of Candle work. Semantic is
/// eventually-consistent and re-reads each file from disk at apply time, so
/// applying it outside the lock still converges on disk truth whatever the order.
///
/// `membership_changed` re-aligns the tier with the lexical membership: an ignore
/// rule may have re-scoped the tree, which the raw batch cannot express — an edit
/// to `.gitignore` is a single path yet can ignore or reveal many files, and only
/// the lexical walk knows the new scope. A newly-ignored file must stop being
/// semantically searchable; a newly-revealed one must get embedded.
/// Takes the slot rather than a captured engine, and re-reads it here, because
/// the tier can be installed *during* a flush: reading it before the drain would
/// skip a batch that nobody else will ever see (the gate hands a drained batch
/// out exactly once). Anything it cannot apply yet is parked in the slot.
pub(crate) fn apply_semantic(
    engine: &LexicalEngine,
    slot: &SemanticSlot,
    paths: &[String],
    membership_changed: bool,
    work: scout_core::pool::Work,
) {
    let Some(sem) = slot.get() else {
        // Enabled but not up yet: keep the paths for the flusher. (Bring-up's
        // reconcile usually covers them, but only if its membership snapshot is
        // taken after this apply — which is not guaranteed.)
        if slot.is_enabled() {
            slot.defer(paths);
        }
        return;
    };
    let mut all = slot.take_pending();
    all.extend_from_slice(paths);
    // A query drains through the gate before it answers, and `sync` is an
    // explicit request, so both embed while a caller waits. Throttling them to
    // the background share would hold the reserve for nobody.
    if !all.is_empty() {
        sem.apply(&all, work);
    }
    // The resync after an ignore-rule edit is on the same caller's clock: it can
    // reveal a large subtree, and answering the query means embedding it first.
    if slot.take_full_reconcile() {
        sem.reconcile(engine.files().as_slice(), &|| false, work);
    } else if membership_changed {
        sem.sync_membership(engine.files().as_slice(), work);
    }
}

pub struct AppState {
    #[cfg(test)]
    pub(crate) full_sync_rebuild_hook: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    /// The workspace generation this state was installed under, stamped once at
    /// build (the initial state is generation 1) and rewritten by `Workspace`
    /// after it bumps on a `load`. Every response served by this state carries it
    /// in `meta.generation`, so the value is bound to the state that produced the
    /// answer rather than re-read from the global at serialization time.
    pub generation: u64,
    pub paths: ScoutPaths,
    pub config: ScoutConfig,
    pub fuzzy_budget_ms: u64,
    pub semantic_config_explicit: bool,
    pub gate: Arc<FreshnessGate>,
    pub engine: Arc<LexicalEngine>,
    /// The semantic tier. Empty until a model is provisioned and loaded — which
    /// may happen well after startup — so read it through `semantic.get()`.
    pub semantic: Arc<SemanticSlot>,
    pub telemetry: Telemetry,
    pub feedback: crate::feedback::Feedback,
    /// The shared worker allowance, so `server_status` can report the interactive
    /// reserve rather than leaving callers to infer it from a slow scan.
    pub pool: std::sync::Arc<scout_core::pool::WorkerPool>,
    pub siblings: Siblings,
    /// Identifies this server run, for continuation tokens.
    ///
    /// A token names a position in a sorted scope and is validated against the
    /// gate's counters — which start at zero on every run. Without this, a token
    /// issued before a restart validates cleanly against a fresh server whose
    /// index has since changed, and the resume partitions the new scope at the
    /// old path: files silently skipped or searched twice. The workspace root is
    /// in it for the same reason, so a token cannot cross between workspaces.
    pub session: String,
    pub fuzzy_snapshots: Arc<crate::fuzzy_snapshot::Cache>,
    pub watcher_active: bool,
    /// Settings that still work but no longer need to be there, reported by
    /// `server_status` so an operator can clean the config up. Advisory only:
    /// nothing here changes behaviour.
    pub obsolete_settings: Vec<String>,
    _watcher: Option<WorkspaceWatcher>,
    // Applies debounce-due batches off the query path; only started when the
    // watcher is (nothing feeds the batcher otherwise).
    _flusher: Option<BackgroundFlusher>,
    // Builds the embedding index in the background and persists it. Declared
    // after the flusher so it drops last — the flusher's thread stops applying
    // before the warmer's final flush, so no embedding is lost on shutdown.
    _warmer: Option<SemanticWarmer>,
}

impl AppState {
    /// Model an OS watcher whose events have not reached this workspace yet.
    #[cfg(test)]
    pub(crate) fn pause_watcher_delivery(&mut self) {
        drop(self._watcher.take());
        drop(self._flusher.take());
        // Any callback already in flight owns the old gate, never this one.
        self.gate = Arc::new(FreshnessGate::default());
        self.watcher_active = true;
    }

    /// `semantic_override` is the process-level `--semantic` / `--no-semantic`
    /// override: `None` leaves the config alone, `Some(v)` forces the tier
    /// either way. The tier is off by default, so a command line can opt *in*
    /// without the caller editing a config file — which is where MCP clients
    /// configure servers.
    ///
    /// `deprecated_no_semantic` records that the obsolete `--no-semantic` flag
    /// was passed, so `server_status` can tell the operator to drop it.
    #[cfg(test)]
    pub fn build(
        root: &Path,
        telemetry: Telemetry,
        feedback: crate::feedback::Feedback,
        semantic_override: Option<bool>,
        deprecated_no_semantic: bool,
        limits: &crate::cli_limits::CliLimits,
    ) -> Result<AppState, String> {
        Self::prepare(
            root,
            telemetry,
            feedback,
            semantic_override,
            deprecated_no_semantic,
            limits,
            None,
            None,
        )
        .map(|mut state| {
            state.activate();
            state
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn prepare(
        root: &Path,
        telemetry: Telemetry,
        feedback: crate::feedback::Feedback,
        semantic_override: Option<bool>,
        deprecated_no_semantic: bool,
        limits: &crate::cli_limits::CliLimits,
        shared_pool: Option<Arc<scout_core::pool::WorkerPool>>,
        scan_deadline: Option<std::time::Instant>,
    ) -> Result<AppState, String> {
        let paths = ScoutPaths::new(root);
        match paths.ensure_layout() {
            Ok(ExcludeOutcome::Failed(reason)) => {
                // Untracked .glider/ is the harmless degraded state; never
                // block indexing on it (invariant 1's warn-and-proceed rule).
                eprintln!("scout: could not add .glider/ to the git exclude file: {reason}");
            }
            Ok(_) => {}
            Err(e) => return Err(format!("cannot create .glider/scout state dir: {e}")),
        }

        let semantic_explicitly_disabled =
            ScoutConfig::declares_semantic_disabled(&paths.config_path);
        let mut config = ScoutConfig::load(&paths.config_path).map_err(|e| e.to_string())?;
        limits.apply(&mut config);
        if config.limits.find_budget_ms != 0
            && crate::cli_limits::deadline(config.limits.find_budget_ms).is_none()
        {
            return Err("limits.find-budget-ms exceeds the supported duration".into());
        }
        // Both switches predate the off-by-default flip. Honour them, and tell
        // the operator which ones now say what is already true.
        //
        // `config` still holds the file's value here: the override below has
        // not been applied yet. That is what makes the --no-semantic test
        // meaningful, so read it into a name rather than leave it resting on
        // statement order.
        let config_enables_semantic = config.semantic.enabled;
        let mut obsolete_settings = Vec::new();
        // Only when dropping the flag would leave the tier off. With
        // `enabled = true` in the file the flag is the only thing holding the
        // tier down, and "you can remove this" would mean "your next start
        // downloads a model and embeds the workspace".
        if deprecated_no_semantic && !config_enables_semantic {
            obsolete_settings.push(
                "--no-semantic is obsolete: the semantic tier is off by default. Remove the flag from your MCP server config."
                    .to_string(),
            );
        }
        if semantic_explicitly_disabled {
            obsolete_settings.push(
                "semantic.enabled = false is redundant: the tier is off by default. You can remove it from .glider/scout/config.toml."
                    .to_string(),
            );
        }
        // Unconditional, unlike the two above: this one has no effect at any
        // value, so there is no setting of it worth keeping.
        if ScoutConfig::declares_strict_count_cap(&paths.config_path) {
            obsolete_settings.push(
                "limits.strict-count-cap no longer does anything: a strict search always counts every match it finds. You can remove it from .glider/scout/config.toml."
                    .to_string(),
            );
        }
        if let Some(enabled) = semantic_override {
            config.semantic.enabled = enabled;
        }
        // Read the repository's `core.ignorecase` once, here, and carry the
        // answer on the config. Every ignore matcher — the walker's and all
        // three of the watcher's — reads it back through
        // `folds_gitignore_case`, and `walk_subtrees` rebuilds a walker per
        // debounced batch, so this must never become a per-batch filesystem
        // read.
        //
        // This is the only detection point in the process: `sync` takes
        // `&AppState` and cannot re-resolve. A hand-edited `.git/config` is
        // therefore picked up on the next start, which is the right trade for a
        // value git writes at clone time and never touches again.
        config.resolve_gitignore_case(root);
        // One allowance for the whole process: the lexical tier and the
        // embedding build draw parallel workers from the same pool, so the
        // configured level bounds the total rather than each of them separately.
        let pool =
            shared_pool.unwrap_or_else(|| scout_core::pool::WorkerPool::new(config.load.workers()));
        let engine = Arc::new(LexicalEngine::new_with_deadline(
            root,
            config.clone(),
            &paths.index_dir,
            Arc::clone(&pool),
            scan_deadline,
        )?);
        let gate = Arc::new(FreshnessGate::default());

        // The semantic tier is brought up entirely off the startup path: the
        // warmer provisions the model if needed, loads it, and installs it here.
        // Nothing here touches candle, so startup no longer waits on a ~90 MB
        // model load even when one is already on disk.
        let semantic = Arc::new(SemanticSlot::new(if config.semantic.enabled {
            SemanticStatus::Provisioning
        } else {
            SemanticStatus::Disabled
        }));

        // Distinct per run and per workspace. The clock is only a tiebreaker for
        // a reused pid, so a coarse value is enough; it never has to be secret,
        // only different from the last run's.
        let session = format!(
            "{}.{}.{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
            root.display()
        );

        let semantic_config_explicit = ScoutConfig::declares_semantic_enabled(&paths.config_path);
        Ok(AppState {
            #[cfg(test)]
            full_sync_rebuild_hook: Mutex::new(None),
            fuzzy_budget_ms: limits.find_budget_ms.unwrap_or(3_000),
            semantic_config_explicit,
            // The value at build time: 1 for the initial state; a `load` bumps
            // and rewrites this before it installs the state (see Workspace::load).
            generation: current_generation(),
            watcher_active: false,
            obsolete_settings,
            session,
            fuzzy_snapshots: Arc::new(crate::fuzzy_snapshot::Cache::default()),
            paths,
            config,
            gate,
            engine,
            semantic,
            telemetry,
            feedback,
            pool,
            siblings: siblings::detect(root),
            _watcher: None,
            _flusher: None,
            _warmer: None,
        })
    }

    /// Start root services only after the complete candidate set validates.
    pub fn activate(&mut self) {
        self._watcher = match WorkspaceWatcher::start(
            self.paths.root.clone(),
            &self.config,
            Arc::clone(&self.gate),
        ) {
            Ok(watcher) => Some(watcher),
            Err(error) => {
                eprintln!("scout: file watcher unavailable ({error}); use sync for freshness");
                None
            }
        };
        self.watcher_active = self._watcher.is_some();
        self._flusher = self.watcher_active.then(|| {
            BackgroundFlusher::start(
                Arc::clone(&self.gate),
                Arc::clone(&self.engine),
                Arc::clone(&self.semantic),
            )
        });
        self._warmer = self.config.semantic.enabled.then(|| {
            SemanticWarmer::start(
                Arc::clone(&self.semantic),
                Arc::clone(&self.engine),
                self.config.semantic.clone(),
                self.paths.root.clone(),
                self.paths.vectors_dir.clone(),
                Arc::clone(&self.pool),
                self.telemetry.clone(),
            )
        });
    }

    /// Stop the background threads and wait for them, bounded.
    ///
    /// Exists so shutdown can be *ordered* rather than left to reference counts:
    /// the warmer records a completed build to telemetry, and telemetry's final
    /// flush drains its queue once and never runs again, so an event enqueued
    /// after that flush is simply lost. Callable through `&self` because the
    /// async runtime's tasks hold their own `Arc<AppState>` clones, so the last
    /// reference does not necessarily go away where the caller stands.
    ///
    /// Idempotent: `Drop` runs the same path and finds it already done.
    pub fn stop_background(&self) {
        if let Some(warmer) = &self._warmer {
            warmer.stop_and_join();
        }
    }

    /// Stop **every** writer of this root's vectors store and persist it, so a
    /// reload that reuses the same store can open it with no other writer active.
    /// Both the semantic warmer and the background flusher write the store (the
    /// flusher's `apply_semantic`), so both are quiesced; then a final flush makes
    /// a `true` return mean "all writers stopped **and** the store is persisted".
    /// No warmer/flusher → nothing to stop. Returns whether it quiesced in time;
    /// the caller refuses the reload on `false`.
    ///
    /// Sequential rather than concurrent: the flusher stops within a tick once
    /// signalled, so the worst case is dominated by a warmer stuck in a download,
    /// which is exactly the case the reload gate exists to refuse.
    pub fn quiesce_stores(&self, timeout: std::time::Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        let vectors_ok = self.quiesce_vectors(timeout);
        let flusher_ok = self
            ._flusher
            .as_ref()
            .is_none_or(|f| f.quiesce(deadline.saturating_duration_since(Instant::now())));
        let lexical_ok = self
            .engine
            .quiesce(deadline.saturating_duration_since(Instant::now()));
        vectors_ok && flusher_ok && lexical_ok
    }

    /// Drain vector writers while the published lexical service remains usable.
    pub fn quiesce_vectors(&self, timeout: std::time::Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        let warmer_ok = self._warmer.as_ref().is_none_or(|w| {
            w.quiesce(deadline.saturating_duration_since(std::time::Instant::now()))
        });
        let flusher_ok = self._flusher.as_ref().is_none_or(|f| {
            f.pause_semantic(deadline.saturating_duration_since(std::time::Instant::now()))
        });
        if !(warmer_ok && flusher_ok) {
            return false;
        }
        // Both writers have stopped; persist any last dirty state before a new
        // engine opens the store. `flush_to_disk` is a no-op on a clean store, so
        // the later `stop_background` flush after the swap is then harmless.
        if let Some(sem) = self.semantic.get() {
            sem.flush_to_disk();
        }
        true
    }

    /// This state's vectors-store directory — the key a reload quiesces on, since
    /// the store (not the root, though they coincide) is what two writers corrupt.
    pub fn vectors_dir(&self) -> &std::path::Path {
        &self.paths.vectors_dir
    }

    /// Freshness gate: drain pending watcher changes into the engine before a
    /// read; returns the revision the query answers at (invariant 6).
    ///
    /// `include_semantic` keeps embedding off the latency path of routes that
    /// cannot use it: only a semantic answer force-drains through the embedder,
    /// so a `target=files` or strict search after a save burst never waits on
    /// Candle. The background flusher still applies semantic off-path, so the
    /// vector index stays fresh regardless.
    /// Drain lexical updates within the caller's shared operation deadline.
    pub fn flush_lexical_deadline(
        &self,
        deadline: Option<std::time::Instant>,
    ) -> Result<u64, String> {
        let mut drained = Vec::new();
        let result = self.gate.flush_with_deadline(deadline, |paths| {
            if deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
                return Err("The find deadline expired before freshness updates.".into());
            }
            if self.semantic.is_enabled() {
                drained = paths.clone();
            }
            self.engine.apply_changes_deadline(paths, deadline)
        });
        self.semantic.defer(&drained);
        result
    }

    pub fn flush_before_read(&self, include_semantic: bool) -> u64 {
        let engine = Arc::clone(&self.engine);
        // Keep the batch whenever the tier is configured, even on a route that
        // will not embed it: the gate hands a drained batch out once, so
        // dropping it here would silently lose those edits from the vector index.
        let keep = self.semantic.is_enabled();
        let mut drained: Vec<String> = Vec::new();
        let mut membership_changed = false;
        let revision = self.gate.flush_before_read(|paths| {
            if keep {
                drained = paths.clone();
            }
            membership_changed = apply_lexical(&engine, paths);
            membership_changed
        });
        if include_semantic {
            // Outside the gate lock — see `apply_semantic`.
            apply_semantic(
                &self.engine,
                &self.semantic,
                &drained,
                membership_changed,
                scout_core::pool::Work::Interactive,
            );
        } else if keep {
            // Hand them to the background flusher rather than paying Candle on
            // a route that cannot use the answer.
            self.semantic.defer(&drained);
        }
        revision
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn progress(total: u64, processed: u64, secs: f64) -> BuildProgress {
        BuildProgress {
            total_bytes: total,
            processed_bytes: processed,
            elapsed: Some(Duration::from_secs_f64(secs)),
        }
    }

    #[test]
    fn inline_state_collapses_the_six_phases_into_four() {
        assert_eq!(SemanticStatus::Disabled.inline_state(), "disabled");
        assert_eq!(SemanticStatus::Provisioning.inline_state(), "building");
        assert_eq!(SemanticStatus::Loading.inline_state(), "building");
        assert_eq!(SemanticStatus::Warming.inline_state(), "building");
        assert_eq!(SemanticStatus::Ready.inline_state(), "ready");
        assert_eq!(
            SemanticStatus::Unavailable("boom".into()).inline_state(),
            "degraded"
        );
    }

    #[test]
    fn meta_carries_percent_and_eta_only_while_warming() {
        // Ready: state only, no progress numbers and no reason.
        let ready = semantic_meta(&SemanticStatus::Ready, Some(progress(1000, 500, 10.0)));
        assert_eq!(ready["state"], "ready");
        assert!(ready.get("percentComplete").is_none());
        assert!(ready.get("etaSeconds").is_none());
        assert!(ready.get("reason").is_none());

        // Disabled: degraded/off states keep the human reason, no numbers even if
        // a stale progress snapshot is handed in.
        let disabled = semantic_meta(&SemanticStatus::Disabled, Some(progress(1000, 500, 10.0)));
        assert_eq!(disabled["state"], "disabled");
        assert!(disabled["reason"].as_str().unwrap().contains("turned off"));
        assert!(disabled.get("percentComplete").is_none());

        // Unavailable → degraded, reason preserved.
        let bad = semantic_meta(&SemanticStatus::Unavailable("no model".into()), None);
        assert_eq!(bad["state"], "degraded");
        assert_eq!(bad["reason"], "no model");

        // Warming with progress: building + numbers.
        let building = semantic_meta(&SemanticStatus::Warming, Some(progress(1000, 500, 10.0)));
        assert_eq!(building["state"], "building");
        assert_eq!(building["percentComplete"], 50.0);
        assert!(building["etaSeconds"].is_u64());
    }

    #[test]
    fn warming_without_progress_or_with_empty_workspace_omits_numbers() {
        // No engine yet (None) → building, no numbers.
        let no_progress = semantic_meta(&SemanticStatus::Warming, None);
        assert_eq!(no_progress["state"], "building");
        assert!(no_progress.get("percentComplete").is_none());
        // total_bytes 0 (nothing to embed) → no divide-by-zero percent.
        let empty = semantic_meta(&SemanticStatus::Warming, Some(progress(0, 0, 5.0)));
        assert!(empty.get("percentComplete").is_none());
        assert!(empty.get("etaSeconds").is_none());
    }

    #[test]
    fn eta_uses_the_prior_at_the_start_then_the_measured_rate() {
        // Past the seed: wall-clock extrapolation. 500/1000 in 10s ⇒ ~10s left.
        assert_eq!(eta_seconds(&progress(4_000_000, 2_000_000, 10.0)), Some(10));
        // Remaining zero ⇒ done now.
        assert_eq!(eta_seconds(&progress(1000, 1000, 3.0)), Some(0));
        // Empty workspace ⇒ no estimate.
        assert_eq!(eta_seconds(&progress(0, 0, 3.0)), None);
        // Below the seed (tiny processed) ⇒ the prior rate over the whole size, not
        // a wild extrapolation from a few bytes.
        let seeded = eta_seconds(&progress(10_000_000, 1000, 0.5)).unwrap();
        let prior = (10_000_000.0 / EMBED_PRIOR_BYTES_PER_SEC).ceil() as u64;
        assert_eq!(seeded, prior);
    }

    #[test]
    fn a_terminally_unavailable_tier_stops_collecting_work_it_cannot_do() {
        // The warmer sets Unavailable and returns, so nothing will ever drain
        // the queue. Retaining there grew `pending` forever on an offline
        // server — one entry per watched change — which the default-on flip
        // turns from a rarity into the ordinary offline path.
        let slot = SemanticSlot::new(SemanticStatus::Provisioning);
        slot.defer(&["a.rs".to_string()]);
        assert_eq!(
            slot.take_pending().len(),
            1,
            "still coming up: worth keeping"
        );

        slot.set_status(SemanticStatus::Unavailable("no model".into()));
        assert!(!slot.is_enabled(), "terminal, so not enabled");
        slot.defer(&["b.rs".to_string()]);
        assert!(
            slot.take_pending().is_empty(),
            "a batch nothing can consume is dropped, not queued"
        );
    }

    #[test]
    fn paths_drained_before_the_tier_is_up_are_kept_for_later() {
        // The gate hands a batch out exactly once, so a flush that cannot embed
        // it must park it rather than drop it — otherwise those edits never
        // reach the vector index.
        let slot = SemanticSlot::new(SemanticStatus::Provisioning);
        assert!(slot.is_enabled());
        slot.defer(&["a.rs".to_string()]);
        slot.defer(&["b.rs".to_string()]);
        assert_eq!(
            slot.take_pending(),
            vec!["a.rs".to_string(), "b.rs".to_string()]
        );
        assert!(slot.take_pending().is_empty(), "taking drains the queue");
    }

    #[test]
    fn a_disabled_tier_is_not_enabled_and_keeps_nothing() {
        let slot = SemanticSlot::new(SemanticStatus::Disabled);
        assert!(!slot.is_enabled());
        assert!(slot.get().is_none());
    }

    #[test]
    fn a_warming_engine_accepts_applies_but_does_not_answer_queries() {
        // The upgrade path: a chunker/model change discards the store, so the
        // installed engine starts empty. It must still receive watcher applies
        // (`get`) while queries stay lexical (`ready`), or a semantic search
        // would report "not in this repo" for code that simply is not embedded
        // yet.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let engine = Arc::new(SemanticEngine::with_embedder(
            root,
            &root.join(".vectors"),
            Box::new(scout_retrieval::FakeEmbedder::new(8)),
            Box::new(scout_retrieval::LineWindowChunker::new(40, 10)),
            "fake",
        ));
        let slot = SemanticSlot::new(SemanticStatus::Loading);
        slot.install(Arc::clone(&engine));
        assert!(slot.get().is_some(), "applies still reach the engine");
        assert!(slot.ready().is_none(), "but queries do not route to it");
        assert!(
            slot.status()
                .reason()
                .is_some_and(|r| r.contains("building")),
            "and the status says why: {:?}",
            slot.status()
        );

        engine.mark_warm();
        slot.mark_ready();
        assert!(slot.ready().is_some(), "warm ⇒ the tier answers");
        assert!(slot.status().reason().is_none(), "and reports available");
    }

    fn ready_slot_with_engine(root: &std::path::Path) -> (SemanticSlot, Arc<SemanticEngine>) {
        let engine = Arc::new(SemanticEngine::with_embedder(
            root,
            &root.join(".vectors"),
            Box::new(scout_retrieval::FakeEmbedder::new(8)),
            Box::new(scout_retrieval::LineWindowChunker::new(40, 10)),
            "fake",
        ));
        let slot = SemanticSlot::new(SemanticStatus::Loading);
        slot.install(Arc::clone(&engine));
        engine.mark_warm();
        slot.mark_ready();
        (slot, engine)
    }

    #[test]
    fn an_idle_status_stays_within_the_four_state_contract() {
        let idle = SemanticStatus::Idle;
        assert_eq!(idle.inline_state(), "building", "no fifth external state");
        assert!(
            idle.reason().is_some_and(|r| r.contains("evicted")),
            "the reason names the evicted state: {:?}",
            idle.reason()
        );
        // False so `defer` drops while evicted — the re-warm reconcile catches up.
        let slot = SemanticSlot::new(SemanticStatus::Idle);
        assert!(
            !slot.is_enabled(),
            "an evicted tier does not accumulate pending"
        );
        slot.defer(&["a.rs".to_string()]);
        assert!(slot.take_pending().is_empty(), "deferred paths are dropped");
    }

    #[test]
    fn evicting_a_ready_tier_frees_the_engine_clears_pending_and_reports_idle() {
        let dir = tempfile::tempdir().unwrap();
        let (slot, _engine) = ready_slot_with_engine(dir.path());
        slot.defer(&["a.rs".to_string(), "b.rs".to_string()]);

        assert!(slot.evict(), "a ready tier evicts");
        assert!(slot.get().is_none(), "the slot no longer holds the engine");
        assert_eq!(slot.status(), SemanticStatus::Idle, "and reports Idle");
        assert!(
            slot.take_pending().is_empty(),
            "eviction clears the deferred queue"
        );
        assert!(!slot.evict(), "a second evict is a no-op — nothing to free");
    }

    #[test]
    fn eviction_only_happens_from_ready() {
        let dir = tempfile::tempdir().unwrap();
        let (slot, _engine) = ready_slot_with_engine(dir.path());
        // Simulate a mid-warm state: never evict an index still being built.
        slot.set_status(SemanticStatus::Warming);
        assert!(!slot.evict(), "a warming tier is not evicted");
        assert!(slot.get().is_some(), "and keeps its engine");
    }

    #[test]
    fn idle_and_rewarm_bookkeeping() {
        let slot = SemanticSlot::new(SemanticStatus::Ready);
        slot.mark_queried();
        assert!(slot.idle_ms() < 1000, "just-queried reads as ~zero idle");
        assert!(!slot.take_rewarm_request(), "no request pending yet");
        slot.request_rewarm();
        assert!(
            slot.take_rewarm_request(),
            "a requested re-warm is consumed once"
        );
        assert!(!slot.take_rewarm_request(), "and only once");
    }

    #[test]
    fn eviction_clears_a_stale_rewarm_request() {
        // A request that lingered from a prior re-warm (set while not Idle, never
        // consumed) must not survive an eviction, or the next idle tick re-warms
        // from it with no new query and reclamation never sticks.
        let dir = tempfile::tempdir().unwrap();
        let (slot, _engine) = ready_slot_with_engine(dir.path());
        slot.request_rewarm();
        assert!(slot.evict(), "a ready tier evicts");
        assert!(
            !slot.take_rewarm_request(),
            "eviction cleared the stale re-warm request"
        );
    }

    #[test]
    fn a_query_snapshot_is_detectably_stale_after_eviction() {
        // #533: `find` re-checks its engine snapshot against the slot after the
        // freshness flush, because an eviction tick can `take` it mid-request. Model
        // the check: a snapshot taken while Ready no longer matches the slot once
        // evicted, so the query degrades instead of answering from a stale index.
        let dir = tempfile::tempdir().unwrap();
        let (slot, _engine) = ready_slot_with_engine(dir.path());
        let snapshot = slot.ready().expect("a ready tier hands out a snapshot");
        assert!(slot.evict(), "a ready tier evicts");
        match slot.ready() {
            None => {} // the serve-arm's `still_serving` is false ⇒ degrade
            Some(current) => assert!(
                !Arc::ptr_eq(&current, &snapshot),
                "even a re-warmed engine is not the old snapshot"
            ),
        }
    }

    #[test]
    fn status_reasons_distinguish_not_ready_yet_from_broken() {
        assert!(
            SemanticStatus::Ready.reason().is_none(),
            "ready reports available with no reason"
        );
        for (status, expect) in [
            (SemanticStatus::Provisioning, "downloading"),
            (SemanticStatus::Loading, "loading"),
            (SemanticStatus::Warming, "building"),
            // Names the way in, not just the state: the tier is off by
            // default, so "off" is usually nobody's decision and the reason has
            // to say how to change it. Match on "pass --semantic" rather than
            // "--semantic", which is a substring of the obsolete "--no-semantic"
            // and would pass against the old wording.
            (SemanticStatus::Disabled, "pass --semantic"),
        ] {
            let reason = status.reason().expect("a not-available tier says why");
            assert!(reason.contains(expect), "{reason}");
        }
        assert_eq!(
            SemanticStatus::Unavailable("model load failed".into())
                .reason()
                .unwrap(),
            "model load failed",
            "a real failure surfaces verbatim"
        );
    }
}
