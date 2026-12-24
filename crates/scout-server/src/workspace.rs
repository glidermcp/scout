//! Immutable root-set snapshots and serialized lifecycle publication.
use crate::feedback::Feedback;
use crate::state::{self, AppState};
use crate::telemetry::Telemetry;
use scout_core::config::ScoutConfig;
use scout_core::pool::WorkerPool;
use scout_core::storage::ScoutPaths;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::{Duration, Instant};

pub const MAX_ROOTS: usize = 16;
const RELOAD_QUIESCE_TIMEOUT: Duration = Duration::from_secs(30);
#[cfg(test)]
type ReaperIdleHook = Arc<dyn Fn() + Send + Sync>;
const RELOAD_RETRY: &str = "The previous root writer still shuts down. Retry load shortly. Its semantic tier can remain frozen.";

#[derive(Clone)]
pub struct RootEntry {
    pub id: String,
    pub state: Arc<AppState>,
    pub semantic_override: Option<bool>,
}

pub struct WorkspaceSet {
    pub generation: u64,
    pub roots: Vec<RootEntry>,
    pub policy: ScoutConfig,
    pub policy_root: PathBuf,
}

impl WorkspaceSet {
    pub fn root_table(&self) -> Value {
        json!(self.roots.iter().map(|entry| json!({"rootId":entry.id,"root":scout_core::paths::normalize_slashes(&entry.state.paths.root.to_string_lossy())})).collect::<Vec<_>>())
    }
    /// Loaded descendants own their files even when they are outside the selector.
    pub fn owns(&self, entry: &RootEntry, relative: &str) -> bool {
        let absolute = entry.state.paths.root.join(relative);
        !self.roots.iter().any(|other| {
            other.id != entry.id
                && other.state.paths.root.starts_with(&entry.state.paths.root)
                && absolute.starts_with(&other.state.paths.root)
        })
    }
    pub fn selected(&self, selector: Option<&Value>) -> Result<Vec<RootEntry>, String> {
        let Some(selector) = selector else {
            return Ok(self.roots.clone());
        };
        let ids = selector
            .as_array()
            .filter(|ids| !ids.is_empty())
            .ok_or("rootIds must be a non-empty array of root IDs.")?;
        let mut seen = HashSet::new();
        for id in ids {
            let id = id.as_str().ok_or("Each rootIds entry must be a string.")?;
            if !seen.insert(id) {
                return Err("rootIds contains a duplicate ID.".into());
            }
            if !self.roots.iter().any(|entry| entry.id == id) {
                return Err(format!(
                    "Unknown rootId '{id}'. Read server_status for current root IDs."
                ));
            }
        }
        Ok(self
            .roots
            .iter()
            .filter(|entry| seen.contains(entry.id.as_str()))
            .cloned()
            .collect())
    }
    pub fn policy_json(&self) -> Value {
        json!({"source":if self.roots.len()==1 {"active-root"} else {"startup-primary-root"},"root":scout_core::paths::normalize_slashes(&self.policy_root.to_string_lossy()),"findBudgetMs":self.policy.limits.find_budget_ms,"syncBudgetMs":self.policy.limits.sync_budget_ms,"parseCap":self.policy.limits.structural_parse_cap,"takeMax":self.policy.limits.take_max,"candidateCap":self.policy.limits.fuzzy_pool.saturating_mul(10),"workers":self.policy.load.workers()})
    }
}

#[derive(Clone)]
pub struct RootRequest {
    pub root: PathBuf,
    /// None means omitted. Some(None) clears an override.
    pub semantic: Option<Option<bool>>,
}

pub struct Transition {
    pub set: Arc<WorkspaceSet>,
    pub added: Vec<String>,
    pub updated: Vec<String>,
    pub unchanged: Vec<String>,
    pub removed: Vec<String>,
    pub policy_changed: bool,
}

struct RetiringState {
    state: Arc<AppState>,
    snapshots: Vec<Weak<WorkspaceSet>>,
}

#[cfg(test)]
type VectorDrainHook = Arc<dyn Fn() -> Result<(), String> + Send + Sync>;

pub struct Workspace {
    current: RwLock<Arc<WorkspaceSet>>,
    pub(crate) build_lock: Arc<Mutex<()>>,
    history: Mutex<Vec<Weak<WorkspaceSet>>>,
    #[cfg(test)]
    pub(crate) drain_hook: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    #[cfg(test)]
    pub(crate) sync_lifecycle_wait_hook: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    #[cfg(test)]
    pub(crate) lifecycle_owner_hook: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    #[cfg(test)]
    pub(crate) unload_admission_hook: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    #[cfg(test)]
    pub(crate) after_vector_drain_hook: Mutex<Option<VectorDrainHook>>,
    #[cfg(test)]
    pub(crate) reaper_idle_hook: Arc<Mutex<Option<ReaperIdleHook>>>,
    telemetry: Telemetry,
    feedback: Feedback,
    semantic_override: Option<bool>,
    deprecated_no_semantic: bool,
    limits: crate::cli_limits::CliLimits,
    admission_find_budget_ms: AtomicU64,
    retiring: Arc<Mutex<HashMap<PathBuf, RetiringState>>>,
    reaper_stop: Arc<AtomicBool>,
    reaper: Mutex<Option<std::thread::JoinHandle<()>>>,
    home_roots: Vec<PathBuf>,
    primary_root: PathBuf,
    primary_policy: ScoutConfig,
    pub pool: Arc<WorkerPool>,
    pub fuzzy_snapshots: Arc<crate::fuzzy_snapshot::Cache>,
    pub session: String,
    pub scan_cache: crate::multi_root::ScanCache,
}

fn root_id(root: &Path) -> String {
    let digest = Sha256::digest(root.as_os_str().as_encoded_bytes());
    format!("root-{}", hex::encode(digest))
}

impl Workspace {
    pub fn new(
        initial: Arc<AppState>,
        telemetry: Telemetry,
        feedback: Feedback,
        semantic_override: Option<bool>,
        deprecated_no_semantic: bool,
        limits: crate::cli_limits::CliLimits,
    ) -> Workspace {
        let root = initial.paths.root.clone();
        let policy = initial.config.clone();
        let pool = Arc::clone(&initial.pool);
        let fuzzy_snapshots = Arc::clone(&initial.fuzzy_snapshots);
        pool.bound_sequential_paths();
        let retiring: Arc<Mutex<HashMap<PathBuf, RetiringState>>> = Arc::default();
        let reaper_stop = Arc::new(AtomicBool::new(false));
        let registry = Arc::clone(&retiring);
        let stop = Arc::clone(&reaper_stop);
        let build_lock = Arc::new(Mutex::new(()));
        let reaper_build = Arc::clone(&build_lock);
        #[cfg(test)]
        let reaper_idle_hook: Arc<Mutex<Option<ReaperIdleHook>>> = Arc::default();
        #[cfg(test)]
        let idle_hook = Arc::clone(&reaper_idle_hook);
        let reaper = std::thread::spawn(move || {
            while !stop.load(Ordering::Acquire) {
                // Store retirement and reopening share lifecycle serialization.
                let Ok(_build) = reaper_build.try_lock() else {
                    std::thread::sleep(Duration::from_millis(20));
                    continue;
                };
                let ready: Vec<_> = registry
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .iter()
                    .filter(|(_, retired)| {
                        retired
                            .snapshots
                            .iter()
                            .all(|snapshot| snapshot.upgrade().is_none())
                    })
                    .map(|(store, retired)| (store.clone(), Arc::clone(&retired.state)))
                    .collect();
                for (store, state) in ready {
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    if state.quiesce_stores(Duration::from_millis(100)) {
                        let mut registry =
                            registry.lock().unwrap_or_else(|error| error.into_inner());
                        if registry
                            .get(&store)
                            .is_some_and(|retired| Arc::ptr_eq(&retired.state, &state))
                        {
                            registry.remove(&store);
                        }
                    }
                }
                drop(_build);
                #[cfg(test)]
                {
                    let hook = idle_hook.lock().unwrap().clone();
                    if let Some(hook) = hook {
                        hook();
                    }
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        let current = Arc::new(WorkspaceSet {
            generation: initial.generation,
            roots: vec![RootEntry {
                id: root_id(&root),
                state: initial,
                semantic_override: None,
            }],
            policy: policy.clone(),
            policy_root: root.clone(),
        });
        let history = Mutex::new(vec![Arc::downgrade(&current)]);
        Workspace {
            current: RwLock::new(current),
            build_lock,
            history,
            #[cfg(test)]
            drain_hook: Mutex::new(None),
            #[cfg(test)]
            sync_lifecycle_wait_hook: Mutex::new(None),
            #[cfg(test)]
            lifecycle_owner_hook: Mutex::new(None),
            #[cfg(test)]
            unload_admission_hook: Mutex::new(None),
            #[cfg(test)]
            after_vector_drain_hook: Mutex::new(None),
            #[cfg(test)]
            reaper_idle_hook,
            telemetry,
            feedback,
            semantic_override,
            deprecated_no_semantic,
            limits,
            admission_find_budget_ms: AtomicU64::new(policy.limits.find_budget_ms),
            retiring,
            reaper_stop,
            reaper: Mutex::new(Some(reaper)),
            home_roots: vec![root.clone()],
            primary_root: root,
            primary_policy: policy,
            pool,
            fuzzy_snapshots,
            session: uuid::Uuid::new_v4().to_string(),
            scan_cache: crate::multi_root::ScanCache::default(),
        }
    }
    pub fn admission_find_budget_ms(&self) -> u64 {
        self.admission_find_budget_ms.load(Ordering::Acquire)
    }
    pub fn fuzzy_budget_ms(&self) -> u64 {
        self.limits.find_budget_ms.unwrap_or(3_000)
    }
    pub fn startup_semantic_override(&self) -> Option<bool> {
        self.semantic_override
    }
    #[cfg(test)]
    pub fn from_prepared(states: Vec<AppState>) -> Self {
        let mut states = states.into_iter();
        let initial = Arc::new(states.next().unwrap());
        let telemetry = initial.telemetry.clone();
        let feedback = initial.feedback.clone();
        let workspace = Self::new(
            initial.clone(),
            telemetry,
            feedback,
            None,
            false,
            Default::default(),
        );
        let mut roots = vec![RootEntry {
            id: root_id(&initial.paths.root),
            state: initial,
            semantic_override: None,
        }];
        roots.extend(states.map(|mut state| {
            state.fuzzy_snapshots = Arc::clone(&workspace.fuzzy_snapshots);
            RootEntry {
                id: root_id(&state.paths.root),
                state: Arc::new(state),
                semantic_override: None,
            }
        }));
        roots.sort_by(|a, b| a.id.cmp(&b.id));
        let old = workspace.snapshot();
        let set = Arc::new(WorkspaceSet {
            generation: old.generation,
            roots,
            policy: old.policy.clone(),
            policy_root: old.policy_root.clone(),
        });
        workspace.remember(&set);
        *workspace.current.write().unwrap() = set;
        workspace
    }
    pub fn start(
        roots: Vec<PathBuf>,
        telemetry: Telemetry,
        feedback: Feedback,
        semantic_override: Option<bool>,
        deprecated_no_semantic: bool,
        limits: crate::cli_limits::CliLimits,
    ) -> Result<Self, String> {
        if roots.is_empty() || roots.len() > MAX_ROOTS {
            return Err(format!("Startup requires between 1 and {MAX_ROOTS} roots."));
        }
        let mut seen = HashSet::new();
        let mut configs = Vec::new();
        for root in &roots {
            if !seen.insert(root) {
                return Err("Startup contains duplicate canonical roots or aliases.".into());
            }
            let mut config = ScoutConfig::load(&ScoutPaths::new(root).config_path)
                .map_err(|error| error.to_string())?;
            limits.apply(&mut config);
            validate_deadlines(&config)?;
            configs.push(config);
        }
        let pool = WorkerPool::new(configs[0].load.workers());
        pool.bound_sequential_paths();
        let mut prepared = Vec::new();
        for root in &roots {
            let state = AppState::prepare(
                root,
                telemetry.clone(),
                feedback.clone(),
                semantic_override,
                deprecated_no_semantic,
                &limits,
                Some(Arc::clone(&pool)),
                Some(Instant::now() + RELOAD_QUIESCE_TIMEOUT),
            )?;
            state
                .engine
                .files_deadline(Some(Instant::now() + RELOAD_QUIESCE_TIMEOUT))?;
            prepared.push(state);
        }
        let fuzzy_snapshots = Arc::clone(&prepared[0].fuzzy_snapshots);
        let mut entries = Vec::new();
        for mut state in prepared {
            state.fuzzy_snapshots = Arc::clone(&fuzzy_snapshots);
            state.activate();
            entries.push(RootEntry {
                id: root_id(&state.paths.root),
                state: Arc::new(state),
                semantic_override: None,
            });
        }
        let initial = Arc::clone(&entries[0].state);
        let primary_policy = initial.config.clone();
        let mut workspace = Self::new(
            initial,
            telemetry,
            feedback,
            semantic_override,
            deprecated_no_semantic,
            limits,
        );
        entries.sort_by(|a, b| a.id.cmp(&b.id));
        let set = Arc::new(WorkspaceSet {
            generation: state::current_generation(),
            roots: entries,
            policy: primary_policy,
            policy_root: roots[0].clone(),
        });
        workspace.remember(&set);
        *workspace
            .current
            .write()
            .unwrap_or_else(|error| error.into_inner()) = set;
        workspace.home_roots = roots;
        Ok(workspace)
    }
    #[cfg(test)]
    pub fn retiring_count(&self) -> usize {
        self.retiring.lock().unwrap().len()
    }
    pub fn telemetry(&self) -> &Telemetry {
        &self.telemetry
    }
    pub fn feedback(&self) -> &Feedback {
        &self.feedback
    }
    pub fn take_max_override(&self) -> Option<usize> {
        self.limits.take_max
    }
    fn remember(&self, set: &Arc<WorkspaceSet>) {
        let mut history = self
            .history
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        history.retain(|snapshot| snapshot.strong_count() > 0);
        history.push(Arc::downgrade(set));
    }
    /// Publish a prepared transaction fixture while the test owns build_lock.
    #[cfg(test)]
    pub(crate) fn publish_fixture(&self, set: Arc<WorkspaceSet>) {
        let mut current = self.current.write().unwrap();
        self.remember(&set);
        *current = set;
    }
    fn snapshots_for(&self, state: &Arc<AppState>) -> Vec<Weak<WorkspaceSet>> {
        self.history
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
            .filter(|snapshot| {
                snapshot.upgrade().is_some_and(|set| {
                    set.roots
                        .iter()
                        .any(|entry| Arc::ptr_eq(&entry.state, state))
                })
            })
            .cloned()
            .collect()
    }
    fn wait_readers(
        &self,
        state: &Arc<AppState>,
        previous: Option<&Arc<WorkspaceSet>>,
        deadline: Instant,
    ) -> Result<(), String> {
        let snapshots = self.snapshots_for(state);
        loop {
            let readers = snapshots.iter().any(|snapshot| {
                snapshot.upgrade().is_some_and(|set| {
                    // Current, local previous, and this temporary upgrade are internal.
                    let internal = if previous.is_some_and(|previous| Arc::ptr_eq(previous, &set)) {
                        3
                    } else {
                        1
                    };
                    Arc::strong_count(&set) > internal
                })
            });
            if !readers {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err("Existing requests still read this root. Retry load shortly.".into());
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    pub fn snapshot_deadline(
        &self,
        deadline: Option<Instant>,
    ) -> Result<Arc<WorkspaceSet>, String> {
        loop {
            match self.current.try_read() {
                Ok(set) => return Ok(Arc::clone(&set)),
                Err(std::sync::TryLockError::Poisoned(error)) => {
                    return Ok(Arc::clone(&error.into_inner()));
                }
                Err(std::sync::TryLockError::WouldBlock) => {
                    if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                        return Err("The find deadline expired while workspace replacement blocked admission. Retry find.".into());
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        }
    }
    pub fn snapshot(&self) -> Arc<WorkspaceSet> {
        Arc::clone(
            &self
                .current
                .read()
                .unwrap_or_else(|error| error.into_inner()),
        )
    }
    #[cfg(test)]
    #[allow(dead_code)]
    pub fn current(&self) -> Option<Arc<AppState>> {
        self.snapshot()
            .roots
            .first()
            .map(|entry| Arc::clone(&entry.state))
    }
    pub fn current_with_generation(&self) -> (Option<Arc<AppState>>, u64) {
        let set = self.snapshot();
        (
            set.roots.first().map(|entry| Arc::clone(&entry.state)),
            set.generation,
        )
    }
    pub fn stop_background(&self) {
        self.reaper_stop.store(true, Ordering::Release);
        if let Some(reaper) = self
            .reaper
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
        {
            let _ = reaper.join();
        }
        for entry in &self.snapshot().roots {
            entry.state.stop_background();
        }
        for state in self
            .retiring
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .values()
        {
            state.state.stop_background();
        }
    }
    fn config(&self, root: &Path, runtime: Option<bool>) -> Result<ScoutConfig, String> {
        let mut config = ScoutConfig::load(&ScoutPaths::new(root).config_path)
            .map_err(|error| error.to_string())?;
        self.limits.apply(&mut config);
        if let Some(enabled) = runtime.or(self.semantic_override) {
            config.semantic.enabled = enabled;
        }
        config.resolve_gitignore_case(root);
        validate_deadlines(&config)?;
        Ok(config)
    }
    #[cfg(test)]
    pub fn load(
        &self,
        root: &Path,
        acknowledge: bool,
        semantic: Option<bool>,
    ) -> Result<Arc<AppState>, String> {
        let transition = self.load_roots(
            vec![RootRequest {
                root: root.to_path_buf(),
                semantic: Some(semantic),
            }],
            false,
            acknowledge,
        )?;
        Ok(Arc::clone(&transition.set.roots[0].state))
    }
    pub fn load_roots(
        &self,
        requests: Vec<RootRequest>,
        add: bool,
        acknowledge: bool,
    ) -> Result<Transition, String> {
        self.load_roots_until(
            requests,
            add,
            acknowledge,
            Instant::now() + RELOAD_QUIESCE_TIMEOUT,
        )
    }
    pub(crate) fn load_roots_until(
        &self,
        requests: Vec<RootRequest>,
        add: bool,
        acknowledge: bool,
        deadline: Instant,
    ) -> Result<Transition, String> {
        if requests.is_empty() || requests.len() > MAX_ROOTS {
            return Err(format!("load requires between 1 and {MAX_ROOTS} roots."));
        }
        let mut canonical = BTreeMap::new();
        for request in requests {
            if !request.root.is_absolute() {
                return Err("load requires an absolute root path.".into());
            }
            let root = scout_core::root::canonical_dir(&request.root).map_err(|error| {
                format!("Cannot use '{}' as a root: {error}", request.root.display())
            })?;
            if !acknowledge && !self.home_roots.iter().any(|home| root.starts_with(home)) {
                return Err(format!(
                    "'{}' is outside the server's workspace family. Pass acknowledge=true to allow it.",
                    root.display()
                ));
            }
            if canonical.insert(root, request.semantic).is_some() {
                return Err("The request contains duplicate canonical roots or aliases.".into());
            }
        }
        let _build = self
            .build_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let previous = self.snapshot();
        let mut desired: BTreeMap<PathBuf, (Option<bool>, ScoutConfig)> = if add {
            previous
                .roots
                .iter()
                .map(|entry| {
                    (
                        entry.state.paths.root.clone(),
                        (entry.semantic_override, entry.state.config.clone()),
                    )
                })
                .collect()
        } else {
            BTreeMap::new()
        };
        let mut named_provenance = BTreeMap::new();
        // Read every named configuration before touching any existing writer or store.
        for (root, override_request) in canonical {
            let old = previous
                .roots
                .iter()
                .find(|entry| entry.state.paths.root == root);
            let runtime = match override_request {
                Some(value) => value,
                None if add => old.and_then(|entry| entry.semantic_override),
                None => None,
            };
            let config = self.config(&root, runtime)?;
            named_provenance.insert(
                root.clone(),
                ScoutConfig::declares_semantic_enabled(&ScoutPaths::new(&root).config_path),
            );
            desired.insert(root, (runtime, config));
        }
        if desired.len() > MAX_ROOTS {
            return Err(format!("The active set exceeds {MAX_ROOTS} roots."));
        }
        let mut current = self
            .current
            .write()
            .unwrap_or_else(|error| error.into_inner());
        #[cfg(test)]
        if let Some(hook) = self.lifecycle_owner_hook.lock().unwrap().clone() {
            hook();
        }
        let mut candidates = Vec::new();
        let mut added = Vec::new();
        let mut updated = Vec::new();
        let mut unchanged = Vec::new();
        for (root, (runtime, config)) in &desired {
            let id = root_id(root);
            let old = previous.roots.iter().find(|entry| entry.id == id);
            if let Some(old) = old
                && (!named_provenance.contains_key(root)
                    || (add
                        && !old.state.engine.is_retired()
                        && !matches!(
                            old.state.semantic.status(),
                            crate::state::SemanticStatus::Unavailable(_)
                        )))
                && old.state.config == *config
                && old.semantic_override == *runtime
                && named_provenance
                    .get(root)
                    .is_none_or(|explicit| old.state.semantic_config_explicit == *explicit)
            {
                unchanged.push(id.clone());
                continue;
            }
            let mut state = AppState::prepare(
                root,
                self.telemetry.clone(),
                self.feedback.clone(),
                runtime.or(self.semantic_override),
                self.deprecated_no_semantic,
                &self.limits,
                Some(Arc::clone(&self.pool)),
                Some(deadline),
            )?;
            state.engine.files_deadline(Some(deadline))?;
            state.generation = previous.generation + 1;
            if old.is_some() {
                updated.push(id.clone());
            } else {
                added.push(id.clone());
            }
            candidates.push((id, *runtime, state));
        }
        // No published service is stopped until every candidate and membership validates.
        let mut drained = Vec::new();
        for (id, _, candidate) in &candidates {
            let store = candidate.paths.vectors_dir.clone();
            if let Some(old) = previous.roots.iter().find(|entry| entry.id == *id) {
                self.wait_readers(&old.state, Some(&previous), deadline)?;
                #[cfg(test)]
                if let Some(hook) = self.drain_hook.lock().unwrap().clone() {
                    hook();
                }
                if old.state.config.semantic.enabled {
                    old.state.semantic.set_status(crate::state::SemanticStatus::Unavailable("The root writer froze for replacement. Retry load to restore its semantic tier.".into()));
                }
                drained.push(Arc::clone(&old.state));
                if !old
                    .state
                    .quiesce_vectors(deadline.saturating_duration_since(Instant::now()))
                {
                    return Err(RELOAD_RETRY.into());
                }
                #[cfg(test)]
                if let Some(hook) = self.after_vector_drain_hook.lock().unwrap().clone() {
                    hook()?;
                }
            }
            let retiring = self
                .retiring
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&store);
            if let Some(retiring) = retiring
                && (self.wait_readers(&retiring.state, None, deadline).is_err()
                    || !retiring
                        .state
                        .quiesce_stores(deadline.saturating_duration_since(Instant::now())))
            {
                self.retiring
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(store, retiring);
                return Err(RELOAD_RETRY.into());
            }
        }
        let removed: Vec<_> = previous
            .roots
            .iter()
            .filter(|entry| !desired.contains_key(&entry.state.paths.root))
            .map(|entry| entry.id.clone())
            .collect();
        let changed = !added.is_empty() || !updated.is_empty() || !removed.is_empty();
        if !changed {
            return Ok(Transition {
                set: previous,
                added,
                updated,
                unchanged,
                removed,
                policy_changed: false,
            });
        }
        let mut entries: Vec<_> = previous
            .roots
            .iter()
            .filter(|entry| unchanged.contains(&entry.id))
            .cloned()
            .collect();
        for (id, runtime, mut state) in candidates {
            state.fuzzy_snapshots = Arc::clone(&self.fuzzy_snapshots);
            state.activate();
            entries.push(RootEntry {
                id,
                state: Arc::new(state),
                semantic_override: runtime,
            });
        }
        entries.sort_by(|a, b| a.id.cmp(&b.id));
        let (policy, policy_root) = if entries.len() == 1 {
            (
                entries[0].state.config.clone(),
                entries[0].state.paths.root.clone(),
            )
        } else {
            (self.primary_policy.clone(), self.primary_root.clone())
        };
        let policy_changed = policy != previous.policy || policy_root != previous.policy_root;
        let set = Arc::new(WorkspaceSet {
            generation: previous.generation + 1,
            roots: entries,
            policy,
            policy_root,
        });
        self.remember(&set);
        self.pool.resize(set.policy.load.workers());
        self.admission_find_budget_ms
            .store(set.policy.limits.find_budget_ms, Ordering::Release);
        *current = Arc::clone(&set);
        drop(current);
        state::set_generation(set.generation);
        for state in drained {
            state.engine.quiesce(Duration::ZERO);
        }
        for old in &previous.roots {
            if !set
                .roots
                .iter()
                .any(|entry| Arc::ptr_eq(&entry.state, &old.state))
            {
                self.retire(Arc::clone(&old.state));
            }
        }
        Ok(Transition {
            set,
            added,
            updated,
            unchanged,
            removed,
            policy_changed,
        })
    }
    fn retire(&self, state: Arc<AppState>) {
        let snapshots = self.snapshots_for(&state);
        self.retiring
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(
                state.vectors_dir().to_path_buf(),
                RetiringState { state, snapshots },
            );
    }
    #[cfg(test)]
    pub fn unload_selected(&self, selector: Option<&Value>) -> Result<Arc<WorkspaceSet>, String> {
        self.unload_transition(selector).map(|(set, _)| set)
    }
    pub fn unload_transition(
        &self,
        selector: Option<&Value>,
    ) -> Result<(Arc<WorkspaceSet>, Vec<String>), String> {
        #[cfg(test)]
        if let Some(hook) = self.unload_admission_hook.lock().unwrap().clone() {
            hook();
        }
        let _build = self
            .build_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let previous = self.snapshot();
        let selected = previous.selected(selector)?;
        if selected.is_empty() {
            return Ok((previous, Vec::new()));
        }
        let removed = selected.iter().map(|entry| entry.id.clone()).collect();
        let roots: Vec<_> = previous
            .roots
            .iter()
            .filter(|entry| !selected.iter().any(|selected| selected.id == entry.id))
            .cloned()
            .collect();
        let (policy, policy_root) = if roots.len() == 1 {
            (
                roots[0].state.config.clone(),
                roots[0].state.paths.root.clone(),
            )
        } else {
            (self.primary_policy.clone(), self.primary_root.clone())
        };
        let set = Arc::new(WorkspaceSet {
            generation: previous.generation + 1,
            roots,
            policy,
            policy_root,
        });
        {
            let mut current = self
                .current
                .write()
                .unwrap_or_else(|error| error.into_inner());
            self.remember(&set);
            self.pool.resize(set.policy.load.workers());
            self.admission_find_budget_ms
                .store(set.policy.limits.find_budget_ms, Ordering::Release);
            *current = Arc::clone(&set);
        }
        state::set_generation(set.generation);
        for entry in selected {
            self.retire(entry.state);
        }
        Ok((set, removed))
    }
    #[cfg(test)]
    pub fn unload(&self) -> u64 {
        self.unload_selected(None)
            .expect("all-root selector is valid")
            .generation
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        self.stop_background();
    }
}

fn validate_deadlines(config: &ScoutConfig) -> Result<(), String> {
    for (name, millis) in [
        ("find", config.limits.find_budget_ms),
        ("sync", config.limits.sync_budget_ms),
    ] {
        if millis != 0 && crate::cli_limits::deadline(millis).is_none() {
            return Err(format!(
                "limits.{name}-budget-ms exceeds the supported duration."
            ));
        }
    }
    Ok(())
}
