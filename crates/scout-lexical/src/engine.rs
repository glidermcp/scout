//! The lexical engine: scout's resident path index (ground truth for strict
//! search and membership) plus the embedded fff picker (fuzzy ranking with
//! frecency). Contract: scout-architecture.md "fff decision" — fff is a
//! dependency wrapped by scout's own surface; strict semantics never route
//! through fff's auto-fallback grep.

use crate::strict::{StrictCaps, StrictOutcome, StrictQuery};
use scout_core::config::ScoutConfig;
use scout_core::ignore_rules::{walk_subtrees, workspace_files};
use scout_core::pool::WorkerPool;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, RwLock};
use std::time::Duration;

use fff_search::{
    FFFMode, FilePicker, FilePickerOptions, FrecencyTracker, FuzzySearchOptions, GrepMode,
    GrepSearchOptions, PaginationArgs, QueryParser, SharedFilePicker, SharedFrecency,
};

/// A ranked fuzzy file-name hit.
#[derive(Debug, Clone)]
pub struct FuzzyFileHit {
    pub path: String,
    pub score: i32,
}

/// A ranked fuzzy content hit (one matched line).
#[derive(Debug, Clone)]
pub struct FuzzyContentHit {
    pub path: String,
    /// 1-based line.
    pub line: u64,
    /// 1-based column. NOTE: byte-derived (fff reports byte columns and only
    /// a truncated line); acceptable for ranked fuzzy results, never used on
    /// the strict path where columns are character-exact.
    pub column: u64,
    /// fff's truncated line text.
    pub preview: String,
    /// Character-offset spans into `preview`.
    pub spans: Vec<(usize, usize)>,
    pub score: i32,
}

pub struct FuzzyPage<T> {
    pub hits: Vec<T>,
    /// The fff index had not finished its initial scan: results are ranked
    /// over what has been indexed so far (`meta.partial`).
    pub index_partial: bool,
    pub total_matched: usize,
    /// Offset to pass to the next page; `None` when the index is exhausted.
    /// Lets a scoped caller keep fetching until its filtered page fills
    /// instead of losing in-scope hits that rank just past the pool.
    pub next_offset: Option<usize>,
}

pub struct LexicalEngine {
    root: PathBuf,
    config: ScoutConfig,
    /// Sorted, workspace-relative, forward-slash. The strict tier's ground
    /// truth; refreshed by the freshness gate's apply.
    files: RwLock<Arc<Vec<String>>>,
    membership_initialized: AtomicBool,
    picker: SharedFilePicker,
    frecency: SharedFrecency,
    scan_seen: AtomicBool,
    fuzzy_available: bool,
    retired: AtomicBool,
    /// The allowance this engine draws parallel workers from, shared with the
    /// embedding build so the two cannot each take the whole machine.
    pool: Arc<WorkerPool>,
}

// FFF cancellation starts after its filesystem walk. A token remains held until
// both the scan and the content pass exit, even after the root is discarded.
static INITIAL_SCAN: LazyLock<Arc<ScanAdmission>> =
    LazyLock::new(|| Arc::new(ScanAdmission::default()));
#[derive(Default)]
struct ScanAdmission {
    active: Mutex<bool>,
    changed: Condvar,
}
struct ScanToken(Arc<ScanAdmission>);
impl ScanAdmission {
    fn acquire(
        self: &Arc<Self>,
        deadline: Option<std::time::Instant>,
    ) -> Result<ScanToken, String> {
        let mut active = self
            .active
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        while *active {
            if deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
                return Err("The root scan could not obtain admission. Retry load.".into());
            }
            active = self
                .changed
                .wait_timeout(active, Duration::from_millis(10))
                .unwrap_or_else(|error| error.into_inner())
                .0;
        }
        if deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
            return Err("The root scan could not obtain admission. Retry load.".into());
        }
        *active = true;
        Ok(ScanToken(Arc::clone(self)))
    }
}
impl Drop for ScanToken {
    fn drop(&mut self) {
        *self
            .0
            .active
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = false;
        self.0.changed.notify_all();
    }
}

impl LexicalEngine {
    /// Build the engine and spawn the fff background indexer (its own scan
    /// thread + watcher). fff failures degrade fuzzy — they never block the
    /// strict tier, which depends only on scout's own walker.
    pub fn new(
        root: &Path,
        config: ScoutConfig,
        index_dir: &Path,
        pool: Arc<WorkerPool>,
    ) -> LexicalEngine {
        Self::new_with_deadline(root, config, index_dir, pool, None)
            .expect("unbounded scan admission")
    }

    pub fn new_with_deadline(
        root: &Path,
        config: ScoutConfig,
        index_dir: &Path,
        pool: Arc<WorkerPool>,
        deadline: Option<std::time::Instant>,
    ) -> Result<LexicalEngine, String> {
        let token = INITIAL_SCAN.acquire(deadline)?;
        let picker = SharedFilePicker::default();
        let frecency = SharedFrecency::default();

        if config.frecency {
            let db_dir = index_dir.join("frecency");
            if std::fs::create_dir_all(&db_dir).is_ok()
                && let Ok(tracker) = FrecencyTracker::open(&db_dir)
            {
                // A frecency open failure (e.g. LMDB on a network drive)
                // leaves the shared slot empty: ranking quality degrades,
                // queries are unaffected (plan risk 6).
                let _ = frecency.init(tracker);
            }
        }

        let fuzzy_available = FilePicker::new_with_shared_state(
            picker.clone(),
            frecency.clone(),
            FilePickerOptions {
                base_path: root.to_string_lossy().into_owned(),
                mode: FFFMode::Ai,
                watch: true,
                enable_content_indexing: true,
                ..Default::default()
            },
        )
        .is_ok();

        if fuzzy_available {
            let scanning = picker.clone();
            std::thread::spawn(move || {
                while !scanning.wait_for_indexing_complete(Duration::from_millis(100)) {}
                drop(token);
            });
        } else {
            drop(token);
        }
        Ok(LexicalEngine {
            root: root.to_path_buf(),
            config,
            files: RwLock::new(Arc::new(Vec::new())),
            membership_initialized: AtomicBool::new(false),
            picker,
            frecency,
            scan_seen: AtomicBool::new(false),
            fuzzy_available,
            retired: AtomicBool::new(false),
            pool,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn fuzzy_available(&self) -> bool {
        self.fuzzy_available && !self.retired.load(Ordering::Acquire)
    }

    /// The current file list, walking the workspace on first use.
    pub fn files(&self) -> Arc<Vec<String>> {
        self.files_deadline(None).unwrap_or_else(|_| {
            Arc::clone(&self.files.read().unwrap_or_else(|error| error.into_inner()))
        })
    }
    /// Initialize membership once, including an empty root, within one deadline.
    pub fn files_deadline(
        &self,
        deadline: Option<std::time::Instant>,
    ) -> Result<Arc<Vec<String>>, String> {
        if !self.membership_initialized.load(Ordering::Acquire) {
            self.refresh_files_deadline(deadline)?;
        }
        Ok(Arc::clone(
            &self.files.read().unwrap_or_else(|error| error.into_inner()),
        ))
    }
    pub fn is_retired(&self) -> bool {
        self.retired.load(Ordering::Acquire)
    }

    /// Re-walk the workspace (membership ground truth) and swap the cached
    /// list. Returns whether anything changed — the gate's revision rule.
    pub fn refresh_files(&self) -> bool {
        let _lease = self.pool.lease(1);
        let fresh = workspace_files(&self.root, &self.config).unwrap_or_default();
        let fresh = Arc::new(fresh);
        let mut slot = self.files.write().unwrap_or_else(|e| e.into_inner());
        let changed = **slot != *fresh;
        if changed {
            *slot = fresh;
        }
        self.membership_initialized.store(true, Ordering::Release);
        changed
    }

    /// Keep the previous membership until the full walk succeeds within its deadline.
    pub fn refresh_files_deadline(
        &self,
        deadline: Option<std::time::Instant>,
    ) -> Result<bool, String> {
        let _lease = self
            .pool
            .lease_until(1, scout_core::pool::Work::Interactive, deadline, &|| false)
            .ok_or("The rescan deadline expired while waiting for workers.")?;
        let walker = scout_core::ignore_rules::workspace_walker(&self.root, &self.config)
            .map_err(|error| error.to_string())?;
        let mut files = Vec::new();
        for entry in walker {
            if deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
                return Err(
                    "The rescan deadline expired. The previous index remains usable.".into(),
                );
            }
            let entry =
                entry.map_err(|error| format!("The rescan cannot read a subtree: {error}"))?;
            if entry.file_type().is_some_and(|kind| kind.is_file())
                && let Some(path) =
                    scout_core::paths::to_workspace_relative(&self.root, entry.path())
            {
                files.push(path);
            }
        }
        files.sort();
        let mut slot = self
            .files
            .write()
            .unwrap_or_else(|error| error.into_inner());
        let changed = **slot != files;
        *slot = Arc::new(files);
        self.membership_initialized.store(true, Ordering::Release);
        Ok(changed)
    }

    /// The freshness gate's apply: update membership incrementally from the
    /// batch instead of re-walking the whole workspace. Correct-by-construction
    /// — every membership decision comes from re-walking the *affected
    /// subtrees* with the real walker (`walk_subtrees`), so nested
    /// `.gitignore`, overrides, and the hidden policy match the full walk
    /// exactly and strict search stays `rg`-parity (invariant 3) — but bounded
    /// to the directories the batch actually touched. Returns whether
    /// membership changed (the gate's revision rule); a root-level change or an
    /// unconfigurable walk falls back to a full re-walk. The parity fuzz
    /// battery pins incremental == full.
    /// Stage membership changes before commit; failed walks leave the old list intact.
    pub fn apply_changes_deadline(
        &self,
        paths: Vec<String>,
        deadline: Option<std::time::Instant>,
    ) -> Result<bool, String> {
        let files = self
            .files
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        for path in &paths {
            if deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
                return Err("The freshness deadline expired. Retry the operation.".into());
            }
            let known_file = files.binary_search(path).is_ok()
                && std::fs::symlink_metadata(self.root.join(path))
                    .is_ok_and(|metadata| metadata.is_file());
            if !known_file || is_ignore_file(path) {
                return self.refresh_files_deadline(deadline);
            }
        }
        Ok(false)
    }

    pub fn apply_changes(&self, changed: Vec<String>) -> bool {
        if changed.is_empty() {
            return false;
        }
        let old = self.files(); // sorted membership; walks on first use

        let mut removals: Vec<String> = Vec::new();
        let mut affected: BTreeSet<String> = BTreeSet::new();
        for path in &changed {
            if is_ignore_file(path) {
                // A .gitignore/.ignore create/edit/delete re-scopes its whole
                // directory subtree — re-walk the parent to pick up newly
                // (un)ignored files.
                affected.insert(parent_dir(path).to_string());
                continue;
            }
            match std::fs::symlink_metadata(self.root.join(path)) {
                Err(_) => removals.push(path.clone()), // deleted (file or dir)
                Ok(md) if md.is_dir() => {
                    affected.insert(path.clone()); // new/renamed dir: re-walk it
                }
                Ok(md) if md.is_file() => {
                    // A modify of an already-indexed regular file changes no
                    // membership (strict reads content from disk); only a new
                    // file does.
                    if old.binary_search(path).is_err() {
                        affected.insert(parent_dir(path).to_string());
                    }
                }
                Ok(_) => {
                    // A non-regular file the walker excludes (a symlink, fifo,
                    // …). Re-walk the parent so a stale regular-file member at
                    // this path is dropped — otherwise strict `read` would
                    // follow a symlink outside the workspace.
                    affected.insert(parent_dir(path).to_string());
                }
            }
        }

        if affected.is_empty() && removals.is_empty() {
            return false; // all modifies — membership unchanged
        }

        // A workspace-root file or root `.gitignore` change (parent dir "")
        // re-scopes everything: fall back to a full re-walk.
        if affected.contains("") {
            return self.refresh_files();
        }

        let affected_dirs: Vec<String> = affected.into_iter().collect();
        let walked = if affected_dirs.is_empty() {
            Vec::new() // a removal-only batch has nothing to re-walk
        } else {
            // The only walk failure is an unconfigurable walker (a malformed
            // config glob) — persistent, so re-walking fully is the safe
            // fallback rather than dropping or looping.
            match walk_subtrees(&self.root, &self.config, &affected_dirs) {
                Ok(w) => w,
                Err(_) => return self.refresh_files(),
            }
        };

        // Splice: drop removed paths and each re-walked subtree range from the
        // old membership, then insert the fresh subtree contents. The BTreeSet
        // keeps the result sorted and deduped.
        let mut set: BTreeSet<String> = old.iter().cloned().collect();
        for removed in &removals {
            set.remove(removed);
            remove_under(&mut set, removed);
        }
        for dir in &affected_dirs {
            // `remove` clears a stale exact member at this path (a file replaced
            // by a directory); `remove_under` clears the subtree.
            set.remove(dir);
            remove_under(&mut set, dir);
        }
        set.extend(walked);

        let new: Vec<String> = set.into_iter().collect();
        let changed_membership = old.as_slice() != new.as_slice();
        if changed_membership {
            let mut slot = self.files.write().unwrap_or_else(|e| e.into_inner());
            *slot = Arc::new(new);
        }
        changed_membership
    }

    pub fn indexed_count(&self) -> usize {
        self.files().len()
    }

    /// Trigger a full fff rescan (used by `sync {full: true}`). Clears the
    /// scan-complete flag so subsequent fuzzy queries re-wait for the new
    /// scan and report `index_partial` while it is in flight, rather than
    /// answering from the old index despite the sync reporting a rebuild.
    pub fn trigger_fff_rescan(&self) {
        self.scan_seen.store(false, Ordering::Relaxed);
        if !self.retired.load(Ordering::Acquire) {
            let _ = self.picker.trigger_full_rescan_async(&self.frecency);
        }
    }

    /// Cancel the backend and retain the scan token until its walk exits.
    pub fn quiesce(&self, timeout: Duration) -> bool {
        self.retired.store(true, Ordering::Release);
        self.picker.cancel();
        if let Ok(mut slot) = self.picker.write()
            && let Some(picker) = slot.as_mut()
        {
            picker.stop_background_monitor();
        }
        self.picker.wait_for_indexing_complete(timeout)
    }

    /// Wait (bounded) for fff's initial scan; remembers success.
    fn fff_ready(&self, timeout: Duration) -> bool {
        if self.scan_seen.load(Ordering::Relaxed) {
            return true;
        }
        let ready = self.picker.wait_for_indexing_complete(timeout);
        if ready {
            self.scan_seen.store(true, Ordering::Relaxed);
        }
        ready
    }

    /// Ranked fuzzy file-name search (fff matcher + frecency).
    pub fn fuzzy_files(&self, query: &str, offset: usize, limit: usize) -> FuzzyPage<FuzzyFileHit> {
        self.fuzzy_files_with_budget(query, offset, limit, Duration::from_secs(5))
    }
    /// Bound readiness wait with the coordinator's remaining operation budget.
    pub fn fuzzy_files_with_budget(
        &self,
        query: &str,
        offset: usize,
        limit: usize,
        readiness: Duration,
    ) -> FuzzyPage<FuzzyFileHit> {
        let deadline = std::time::Instant::now().checked_add(readiness);
        let Some(lease) = self.pool.lease_until(
            self.pool.capacity(),
            scout_core::pool::Work::Interactive,
            deadline,
            &|| false,
        ) else {
            return FuzzyPage {
                hits: Vec::new(),
                index_partial: true,
                total_matched: 0,
                next_offset: None,
            };
        };
        let index_partial = !self.fff_ready(
            deadline
                .map_or(readiness, |deadline| {
                    deadline.saturating_duration_since(std::time::Instant::now())
                })
                .min(Duration::from_secs(5)),
        );
        let Ok(guard) = self.picker.read() else {
            return FuzzyPage {
                hits: Vec::new(),
                index_partial: true,
                total_matched: 0,
                next_offset: None,
            };
        };
        let Some(picker) = guard.as_ref() else {
            return FuzzyPage {
                hits: Vec::new(),
                index_partial: true,
                total_matched: 0,
                next_offset: None,
            };
        };
        let parser = QueryParser::default();
        let parsed = parser.parse(query);

        let result = picker.fuzzy_search(
            &parsed,
            None,
            FuzzySearchOptions {
                max_threads: lease.workers(),
                pagination: PaginationArgs { offset, limit },
                ..Default::default()
            },
        );
        let mut hits: Vec<FuzzyFileHit> = result
            .items
            .iter()
            .zip(result.scores.iter())
            .map(|(item, score)| FuzzyFileHit {
                path: scout_core::paths::normalize_slashes(&item.relative_path(picker)),
                score: score.total,
            })
            .collect();

        // Re-rank this page so a file the query's acronym actually names comes
        // first. fff scores a subsequence match, which treats every placement
        // of those letters alike, so `LRS` ranked ShowMoreLabelRendererSettings
        // above LedgerRecordStoreService. The pass is confined
        // to what fff already returned: it never adds, removes, or re-pages a
        // result, so paging stays fff's and no hit can be seen twice or lost.
        // Callers page in pools of `limits.fuzzy_pool` (1000 by default), so
        // the window is wide enough to reach a match fff put far down.
        //
        // The bonus goes into the score rather than driving a separate sort, so
        // a caller that sorts by `score` reproduces the order it was given. The
        // sort is stable and fff already returns descending score, so a query
        // that earns no bonus keeps fff's order exactly.
        for hit in &mut hits {
            hit.score += crate::initialism::score_bonus(query, &hit.path);
        }
        hits.sort_by_key(|hit| std::cmp::Reverse(hit.score));

        let fetched = hits.len();
        let next = offset + fetched;
        FuzzyPage {
            hits,
            index_partial,
            total_matched: result.total_matched,
            next_offset: (fetched > 0 && next < result.total_matched).then_some(next),
        }
    }

    /// Ranked fuzzy content search (fff Smith-Waterman per line + frecency).
    /// `file_offset` pages over fff's file list so a scoped caller can keep
    /// fetching until its filtered page fills.
    pub fn fuzzy_content(
        &self,
        query: &str,
        file_offset: usize,
        limit: usize,
        budget_ms: u64,
    ) -> FuzzyPage<FuzzyContentHit> {
        let started = std::time::Instant::now();
        let deadline = if budget_ms == 0 {
            None
        } else {
            started.checked_add(Duration::from_millis(budget_ms))
        };
        let Some(_lease) =
            self.pool
                .lease_until(1, scout_core::pool::Work::Interactive, deadline, &|| false)
        else {
            return FuzzyPage {
                hits: Vec::new(),
                index_partial: true,
                total_matched: 0,
                next_offset: None,
            };
        };
        // Index readiness stays bounded even when the query has no deadline.
        let readiness_ms = if budget_ms == 0 { 5_000 } else { budget_ms };
        let index_partial = !self.fff_ready(Duration::from_millis(readiness_ms));
        let Ok(guard) = self.picker.read() else {
            return FuzzyPage {
                hits: Vec::new(),
                index_partial: true,
                total_matched: 0,
                next_offset: None,
            };
        };
        let Some(picker) = guard.as_ref() else {
            return FuzzyPage {
                hits: Vec::new(),
                index_partial: true,
                total_matched: 0,
                next_offset: None,
            };
        };
        let remaining = budget_ms.saturating_sub(started.elapsed().as_millis() as u64);
        if budget_ms != 0 && remaining == 0 {
            return FuzzyPage {
                hits: Vec::new(),
                index_partial: true,
                total_matched: 0,
                next_offset: None,
            };
        }
        let parser = QueryParser::default();
        let parsed = parser.parse(query);
        let result = picker.grep(
            &parsed,
            &GrepSearchOptions {
                mode: GrepMode::Fuzzy,
                page_limit: limit,
                time_budget_ms: remaining,
                file_offset,
                ..Default::default()
            },
        );
        let next_file_offset = result.next_file_offset;
        let total_files = result.total_files;
        let hits = result
            .matches
            .iter()
            .filter_map(|m| {
                let file = result.files.get(m.file_index)?;
                let preview = m.line_content.clone();
                let spans = m
                    .match_byte_offsets
                    .iter()
                    .filter_map(|&(s, e)| {
                        let (s, e) = (s as usize, e as usize);
                        if e > preview.len()
                            || !preview.is_char_boundary(s)
                            || !preview.is_char_boundary(e)
                        {
                            return None;
                        }
                        let start_c = preview[..s].chars().count();
                        let end_c = start_c + preview[s..e].chars().count();
                        Some((start_c, end_c))
                    })
                    .collect();
                Some(FuzzyContentHit {
                    path: scout_core::paths::normalize_slashes(&file.relative_path(picker)),
                    line: m.line_number,
                    column: m.col as u64 + 1,
                    preview,
                    spans,
                    score: m.fuzzy_score.map(i32::from).unwrap_or(0),
                })
            })
            .collect();
        FuzzyPage {
            hits,
            index_partial,
            total_matched: result.files_with_matches,
            // fff advances next_file_offset; it equals total_files when the
            // whole file list has been swept.
            next_offset: (next_file_offset > file_offset && next_file_offset < total_files)
                .then_some(next_file_offset),
        }
    }

    /// Strict content scan over the path-index ground truth (see strict.rs).
    pub fn strict_content(
        &self,
        files: &[String],
        query: &StrictQuery,
        skip: usize,
        take: usize,
        caps: &StrictCaps,
    ) -> Result<StrictOutcome, String> {
        // Two bounds, both required. `workers_for` keeps a narrow search
        // sequential — a query scoped to one file must not spawn most of the
        // machine to find that out — and the lease keeps this search and a
        // concurrent embedding build inside one shared allowance rather than
        // each taking the configured level.
        let lease = self
            .pool
            .lease_until(
                crate::strict::workers_for(files.len(), self.pool.capacity()),
                scout_core::pool::Work::Interactive,
                caps.deadline,
                &|| false,
            )
            .ok_or("The find deadline expired while waiting for workers.")?;
        crate::strict::scan_content_with_workers(
            &self.root,
            files,
            query,
            skip,
            take,
            caps,
            crate::strict::workers_for(files.len(), lease.workers()),
        )
    }
}

/// A `.gitignore`/`.ignore` change re-scopes its directory subtree.
fn is_ignore_file(path: &str) -> bool {
    matches!(basename(path), ".gitignore" | ".ignore")
}

fn basename(path: &str) -> &str {
    path.rsplit_once('/').map_or(path, |(_, base)| base)
}

/// The parent directory of a workspace-relative path; `""` for a root-level
/// path (`"README.md"` → `""`, `"src/a.rs"` → `"src"`).
fn parent_dir(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(parent, _)| parent)
}

/// Remove every membership entry under directory `dir` (the `dir/` prefix
/// range in the sorted set).
fn remove_under(set: &mut BTreeSet<String>, dir: &str) {
    let prefix = format!("{dir}/");
    let under: Vec<String> = set
        .range(prefix.clone()..)
        .take_while(|entry| entry.starts_with(&prefix))
        .cloned()
        .collect();
    for entry in under {
        set.remove(&entry);
    }
}

impl Drop for LexicalEngine {
    fn drop(&mut self) {
        self.quiesce(Duration::ZERO);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    /// Deterministic PRNG (no external crate) so a failure reproduces exactly.
    struct Lcg(u64);
    impl Lcg {
        fn next_u64(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            self.0
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next_u64() >> 33) as usize % n
        }
    }

    fn engine_on(root: &Path) -> LexicalEngine {
        // frecency off avoids the LMDB store; the membership list (what we test)
        // is independent of fff, which stays a background no-op here.
        let config = ScoutConfig {
            frecency: false,
            ..Default::default()
        };
        LexicalEngine::new(
            root,
            config,
            &root.join(".glider/scout/index"),
            WorkerPool::new(
                std::thread::available_parallelism()
                    .map(|n| n.get())
                    .unwrap_or(1),
            ),
        )
    }

    fn write(root: &Path, rel: &str, content: &str) {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    #[test]
    fn parity_incremental_matches_full_walk_over_random_edits() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let config = ScoutConfig {
            frecency: false,
            ..Default::default()
        };

        // Seed: a root .gitignore, a permanent file (so membership never empties
        // and `files()` never re-walks behind our back), and a starting tree.
        write(root, ".gitignore", "/build/\n*.log\n");
        write(root, "keep.rs", "permanent");
        write(root, "src/a.rs", "a");
        write(root, "docs/notes.md", "n");

        let engine = engine_on(root);
        let _ = engine.files(); // prime the initial walk

        // A pool spanning the tricky cases: normal files, a nested .gitignore
        // and the sibling it ignores, hidden (indexed) files, and gitignored
        // paths (must never enter membership even when offered).
        let pool = [
            "src/a.rs",
            "src/b.rs",
            "src/nested/c.rs",
            "src/nested/.gitignore",
            "src/nested/ignored.rs",
            ".github/workflows/ci.yml",
            ".env.example",
            "docs/notes.md",
            "build/out.txt",
            "app.log",
        ];

        let mut rng = Lcg(0x5EED_1234_ABCD_0001);
        for iter in 0..400 {
            let edits = 1 + rng.below(3);
            let mut batch: Vec<String> = Vec::new();
            for _ in 0..edits {
                let rel = pool[rng.below(pool.len())];
                let abs: PathBuf = root.join(rel);
                match rng.below(3) {
                    0 => {
                        // The nested .gitignore ignores its sibling; other files
                        // get arbitrary content.
                        let content = if rel.ends_with(".gitignore") {
                            "ignored.rs\n"
                        } else {
                            "x"
                        };
                        write(root, rel, content);
                    }
                    1 => {
                        // modify (only meaningful if it exists)
                        if abs.exists() {
                            write(root, rel, "y");
                        }
                    }
                    _ => {
                        let _ = fs::remove_file(&abs);
                    }
                }
                batch.push(rel.to_string());
            }

            engine.apply_changes(batch.clone());

            let incremental = engine.files();
            let full = scout_core::ignore_rules::workspace_files(root, &config).unwrap();
            assert_eq!(
                incremental.as_slice(),
                full.as_slice(),
                "iter {iter}: incremental membership diverged from the full walk \
                 after batch {batch:?}"
            );
        }
    }

    #[test]
    fn nested_gitignore_add_and_remove_rescopes_subtree() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "keep.rs", "k");
        write(root, "src/main.rs", "m");
        write(root, "src/gen.rs", "g");

        let engine = engine_on(root);
        assert!(engine.files().contains(&"src/gen.rs".to_string()));

        // Add a nested .gitignore that ignores gen.rs → it leaves membership.
        write(root, "src/.gitignore", "gen.rs\n");
        engine.apply_changes(vec!["src/.gitignore".to_string()]);
        assert!(!engine.files().contains(&"src/gen.rs".to_string()));
        assert!(engine.files().contains(&"src/main.rs".to_string()));

        // Remove the .gitignore → gen.rs is indexable again.
        std::fs::remove_file(root.join("src/.gitignore")).unwrap();
        engine.apply_changes(vec!["src/.gitignore".to_string()]);
        assert!(engine.files().contains(&"src/gen.rs".to_string()));
    }

    #[test]
    fn deleted_directory_removes_its_whole_range() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "keep.rs", "k");
        write(root, "pkg/a.rs", "a");
        write(root, "pkg/sub/b.rs", "b");

        let engine = engine_on(root);
        assert_eq!(engine.files().len(), 3);

        std::fs::remove_dir_all(root.join("pkg")).unwrap();
        // The watcher may only report the directory path itself.
        engine.apply_changes(vec!["pkg".to_string()]);

        let files = engine.files();
        assert_eq!(files.as_slice(), &["keep.rs".to_string()]);
    }

    #[test]
    fn modify_of_existing_member_is_a_noop() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "keep.rs", "k");
        write(root, "src/a.rs", "a");

        let engine = engine_on(root);
        let _ = engine.files();

        write(root, "src/a.rs", "a2"); // modify an existing member
        let changed = engine.apply_changes(vec!["src/a.rs".to_string()]);
        assert!(
            !changed,
            "modifying an already-indexed file changes no membership"
        );
    }

    #[test]
    fn new_file_under_new_directory_is_added() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "keep.rs", "k");

        let engine = engine_on(root);
        let _ = engine.files();

        write(root, "feature/new/mod.rs", "m");
        let changed = engine.apply_changes(vec!["feature/new/mod.rs".to_string()]);
        assert!(changed);
        assert!(engine.files().contains(&"feature/new/mod.rs".to_string()));
    }

    #[test]
    fn file_replaced_by_directory_drops_the_stale_file_member() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "keep.rs", "k");
        write(root, "src/item", "a file named item");

        let engine = engine_on(root);
        assert!(engine.files().contains(&"src/item".to_string()));

        // Replace the file `src/item` with a directory containing a file.
        std::fs::remove_file(root.join("src/item")).unwrap();
        write(root, "src/item/mod.rs", "m");
        engine.apply_changes(vec!["src/item".to_string()]);

        let files = engine.files();
        assert!(
            !files.contains(&"src/item".to_string()),
            "the obsolete file path is removed, not left as a non-file member"
        );
        assert!(files.contains(&"src/item/mod.rs".to_string()));
    }

    #[cfg(unix)]
    #[test]
    fn file_replaced_by_symlink_is_removed_from_membership() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "keep.rs", "k");
        write(root, "src/a.rs", "a");

        let engine = engine_on(root);
        assert!(engine.files().contains(&"src/a.rs".to_string()));

        // Replace the regular file with a symlink; the walker excludes symlinks,
        // so the stale member must be dropped (else strict `read` would follow
        // the link, potentially outside the workspace).
        std::fs::remove_file(root.join("src/a.rs")).unwrap();
        std::os::unix::fs::symlink(root.join("keep.rs"), root.join("src/a.rs")).unwrap();
        engine.apply_changes(vec!["src/a.rs".to_string()]);

        assert!(
            !engine.files().contains(&"src/a.rs".to_string()),
            "a member that became a symlink is dropped"
        );
    }
}
