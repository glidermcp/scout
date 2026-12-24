//! Semantic bring-up: provision the model, load it, build the index, persist it.
//!
//! None of this can happen on the startup or query path — provisioning downloads
//! ~90 MB and embedding a whole repo takes minutes — and none of it is needed
//! for correctness, because `find target=semantic` degrades to lexical until the
//! tier is ready. So one dedicated thread owns the whole sequence:
//!
//! 1. **Provision** — download + verify the model if it is not already on disk
//!    (off by default; `--semantic` or `semantic.enabled = true` opts in —
//!    see [`scout_provision::ensure_model`]).
//! 2. **Load** — mmap it into candle.
//! 3. **Withdraw** — drop chunks for paths the chunker no longer admits, before
//!    anyone can query them. A warm store publishes as `Ready` immediately, so
//!    this has to precede the install rather than wait for step 5.
//! 4. **Install** — publish the engine into the [`SemanticSlot`], which is what
//!    makes `find` start answering semantically.
//! 5. **Warm** — reconcile the full membership once, re-embedding only stale or
//!    new files thanks to content-hash freshness.
//! 6. **Persist** — flush the dirty store periodically and once more on shutdown.
//!
//! Every step reports into the slot's status so `server_status` can say whether
//! the tier is downloading, loading, ready, or broken — otherwise a user cannot
//! tell "not yet" from "misconfigured". Cancellation is polled between and
//! within steps, so dropping this thread during a download or a cold embed stops
//! promptly instead of making process exit wait it out.

use crate::state::{SemanticSlot, SemanticStatus};
use scout_core::config::SemanticConfig;
use scout_lexical::LexicalEngine;
use scout_semantic::{SemanticEngine, SemanticLoad};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// How often the thread persists a dirty store. `flush_to_disk` is a no-op when
/// nothing changed, so this writes only during active indexing; a crash between
/// flushes just re-embeds the stale files next start (content-hash recoverable).
const FLUSH_INTERVAL: Duration = Duration::from_secs(3);

/// How long shutdown waits for the bring-up thread before detaching it. Long
/// enough for the ordinary case (parked on the flush condvar, wakes at once),
/// short enough that process exit is never perceptibly blocked.
const SHUTDOWN_JOIN_TIMEOUT: Duration = Duration::from_secs(2);

/// Poll `flag` until it is set or `timeout` elapses; return whether it was set.
/// Backs the reload quiesce gate (see [`SemanticWarmer::quiesce`] and
/// [`crate::flusher::BackgroundFlusher::quiesce`]) — a coarse 20 ms poll is ample
/// for a gate measured in seconds.
pub(crate) fn wait_for_flag(flag: &AtomicBool, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while !flag.load(Ordering::Acquire) {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    true
}

/// Owns the bring-up/persistence thread; dropping it stops and joins the thread
/// and does one final flush (RAII, like `BackgroundFlusher`).
pub struct SemanticWarmer {
    stop: Arc<(Mutex<bool>, Condvar)>,
    slot: Arc<SemanticSlot>,
    /// Set by the worker thread as its **last act** — after its final flush — so a
    /// reader can observe that the thread has stopped writing the vectors store
    /// *even after the join handle has been consumed*. This is what makes a reload
    /// gate ([`quiesce`](Self::quiesce)) retryable: the handle is a one-shot
    /// (`stop_and_join` moves it into a joiner thread), but this flag stays
    /// observable, so a refused reload's retry can still tell whether the previous
    /// build has finished.
    exited: Arc<AtomicBool>,
    /// Behind a `Mutex` so [`stop_and_join`](Self::stop_and_join) can take it
    /// through a shared reference. Shutdown has to be callable *before* the last
    /// `Arc<AppState>` goes away — the telemetry flush must not run while this
    /// thread can still enqueue — and waiting for `Drop` would tie that ordering
    /// to a reference count held by tasks in the async runtime.
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl SemanticWarmer {
    pub fn start(
        slot: Arc<SemanticSlot>,
        engine: Arc<LexicalEngine>,
        cfg: SemanticConfig,
        root: PathBuf,
        vectors_dir: PathBuf,
        pool: Arc<scout_core::pool::WorkerPool>,
        telemetry: crate::telemetry::Telemetry,
    ) -> SemanticWarmer {
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let stop_thread = Arc::clone(&stop);
        let slot_thread = Arc::clone(&slot);
        let exited = Arc::new(AtomicBool::new(false));
        let exited_thread = Arc::clone(&exited);
        let handle = std::thread::Builder::new()
            .name("scout-semantic-warmer".to_string())
            .spawn(move || {
                let (lock, cvar) = &*stop_thread;
                let cancelled = || *lock.lock().unwrap_or_else(|e| e.into_inner());

                // Steps 1-5. Contained so a panic anywhere in provisioning or the
                // embed path leaves the tier degraded rather than taking the
                // process down.
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    bring_up(
                        &BringUp {
                            slot: &slot_thread,
                            engine: &engine,
                            cfg: &cfg,
                            root: &root,
                            vectors_dir: &vectors_dir,
                            telemetry: &telemetry,
                        },
                        Arc::clone(&pool),
                        &cancelled,
                    );
                }));

                // Step 6: persist a dirty store until asked to stop.
                loop {
                    let should_stop = {
                        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                        if *guard {
                            true
                        } else {
                            let (guard, _timeout) = cvar
                                .wait_timeout(guard, FLUSH_INTERVAL)
                                .unwrap_or_else(|e| e.into_inner());
                            *guard
                        }
                    };
                    if should_stop {
                        break;
                    }
                    // The persist tick is also the semantic tier's lifecycle check
                    //: evict a `Ready` index that has gone idle, re-warm an
                    // evicted one a query has asked for, and otherwise flush.
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let idle_threshold_ms = cfg.idle_evict_minutes.saturating_mul(60_000);
                        match slot_thread.status() {
                            SemanticStatus::Ready
                                if idle_threshold_ms > 0
                                    && slot_thread.idle_ms() > idle_threshold_ms =>
                            {
                                slot_thread.evict();
                            }
                            SemanticStatus::Idle if slot_thread.take_rewarm_request() => {
                                rewarm(
                                    &BringUp {
                                        slot: &slot_thread,
                                        engine: &engine,
                                        cfg: &cfg,
                                        root: &root,
                                        vectors_dir: &vectors_dir,
                                        telemetry: &telemetry,
                                    },
                                    Arc::clone(&pool),
                                    &cancelled,
                                );
                            }
                            _ => {
                                if let Some(sem) = slot_thread.get() {
                                    sem.flush_to_disk();
                                }
                            }
                        }
                    }));
                }
                // Final flush, then publish that this thread has stopped writing.
                // `exited` is set *after* the flush and is the last thing the
                // worker does, so an observer that sees it can safely install a new
                // warmer on the same vectors store (see `quiesce`). Ordering::Release
                // pairs with the Acquire load there.
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    if let Some(sem) = slot_thread.get() {
                        sem.flush_to_disk();
                    }
                }));
                exited_thread.store(true, Ordering::Release);
            })
            .expect("spawn scout-semantic-warmer thread");
        SemanticWarmer {
            stop,
            slot,
            exited,
            handle: Mutex::new(Some(handle)),
        }
    }
}

/// Provision → load → withdraw → install → warm. Records why at each step; any
/// failure
/// leaves the tier unavailable with a reason and `find` answering lexically.
struct BringUp<'a> {
    slot: &'a SemanticSlot,
    engine: &'a LexicalEngine,
    cfg: &'a SemanticConfig,
    root: &'a std::path::Path,
    vectors_dir: &'a std::path::Path,
    telemetry: &'a crate::telemetry::Telemetry,
}

fn bring_up(
    w: &BringUp<'_>,
    pool: Arc<scout_core::pool::WorkerPool>,
    cancelled: &dyn Fn() -> bool,
) {
    let &BringUp { slot, cfg, .. } = w;
    // 1. Provision. `ensure_model` returns immediately when the model is already
    //    on disk, so the common case costs one directory check and no network.
    let already_present = scout_core::model::resolve_model_dir(cfg)
        .is_some_and(|d| scout_core::model::model_files_present(&d));
    slot.set_status(if already_present {
        SemanticStatus::Loading
    } else {
        SemanticStatus::Provisioning
    });
    // `cancelled` goes in too: provisioning is the longest step by far, and a
    // shutdown during it must stop within a buffer rather than after ~90 MB.
    if let Err(reason) =
        scout_provision::ensure_model(cfg, &|line| eprintln!("scout: {line}"), cancelled)
    {
        slot.set_status(SemanticStatus::Unavailable(reason));
        return;
    }
    if cancelled() {
        return;
    }
    // 2-6: load the model + on-disk store and build the index. Shared with re-warm.
    // First bring-up publishes early (a cold build runs minutes; watcher edits must
    // reach the engine during it).
    warm_from_disk(w, pool, cancelled, true);
}

/// Idle re-warm: the tier was evicted after idle, so its store is still on
/// disk but the model must be **verified present, never fetched** — a re-warm that
/// downloaded would make a `find` a transitive network trigger, breaking the "only
/// `send_feedback` and `load` reach the network" contract. Model absent (deleted
/// while evicted) ⇒ `Unavailable`; present ⇒ steps 2-6 from disk, embed-free.
fn rewarm(w: &BringUp<'_>, pool: Arc<scout_core::pool::WorkerPool>, cancelled: &dyn Fn() -> bool) {
    let &BringUp { slot, cfg, .. } = w;
    // Do not begin a re-warm while shutting down: `warm_from_disk`'s reconcile
    // would only bail out partway, and there is no point opening the store to
    // abandon it. It stays `Idle` and the next process warms it.
    if cancelled() {
        return;
    }
    let present = scout_core::model::resolve_model_dir(cfg)
        .is_some_and(|d| scout_core::model::model_files_present(&d));
    if !present {
        slot.set_status(SemanticStatus::Unavailable(
            "model missing; re-enable with load{semantic:true}".to_string(),
        ));
        return;
    }
    // Re-warm reconciles *before* publishing (`false`): the store may be stale from
    // idle-period edits, so it is not served `Ready` until the catch-up completes.
    warm_from_disk(w, pool, cancelled, false);
}

/// Steps 2-6: load the model into candle, open the on-disk store, withdraw
/// no-longer-admitted chunks, publish the engine, reconcile full membership
/// (embed-free when content hashes match), and mark ready. Assumes the model is on
/// disk — the caller provisioned it (first bring-up) or verified it (re-warm) — so
/// this path never downloads.
fn warm_from_disk(
    w: &BringUp<'_>,
    pool: Arc<scout_core::pool::WorkerPool>,
    cancelled: &dyn Fn() -> bool,
    // First bring-up publishes the engine *before* the reconcile, so watcher edits
    // reach it during a cold build that can run minutes. A re-warm passes `false`:
    // its store may be stale (edits landed while the tier was idle) and its warm
    // marker would otherwise install it `Ready` before the hash-only catch-up runs.
    // The re-warm reconcile is seconds, so it runs *first* and installs `Ready` only
    // once the store covers the workspace again — never serving a known-stale answer.
    install_early: bool,
) {
    let &BringUp {
        slot,
        engine,
        cfg,
        root,
        vectors_dir,
        telemetry,
    } = w;
    // 2. Load into candle. The declaration chunker embeds whole functions/types
    //    where a grammar covers the file, line-windowing everything else.
    //
    // The background share, not the pool capacity. This build runs as background
    // work, so the reserve is a ceiling it can never cross - reporting capacity
    // described parallelism it could not receive, and the telemetry spec
    // normalizes build duration by this number, so the error propagated into
    // every comparison across versions and load levels.
    //
    // Still an allowance rather than the parallelism a batch got: `gather` leases
    // from a pool shared with the lexical tier, so a concurrent query can leave a
    // batch fewer workers than this. Telemetry names it `workerLimit` for exactly
    // that reason.
    let worker_limit = pool.share_for(scout_core::pool::Work::Background);
    slot.set_status(SemanticStatus::Loading);
    let chunker = Box::new(crate::chunker::DeclarationChunker::with_filter(
        cfg.chunk_size,
        cfg.chunk_overlap,
        &cfg.exclude_globs(),
        &cfg.include_globs(),
    ));
    // Annotated because the first use below is a method call rather than
    // `Arc::clone(&loaded)`, which is what used to pin the type.
    let loaded: Arc<SemanticEngine> =
        match SemanticEngine::load(root, cfg, vectors_dir, chunker, pool) {
            SemanticLoad::Ready(e) => Arc::from(e),
            SemanticLoad::Disabled => {
                slot.set_status(SemanticStatus::Disabled);
                return;
            }
            SemanticLoad::Unavailable(reason) => {
                slot.set_status(SemanticStatus::Unavailable(reason));
                return;
            }
        };
    if cancelled() {
        return;
    }

    // 3. Withdraw anything the chunker no longer admits, *before* publishing.
    //    A warm store installs as `Ready` immediately (`SemanticSlot::install`),
    //    while the reconcile that would prune it runs in step 4 — so on the first
    //    start after a release that adds names to the built-in low-signal list,
    //    the tier would answer from the very payloads it is withdrawing, for as
    //    long as the sweep takes. This pass is I/O-free: admission is a question
    //    about the path, and the file map already holds every path with chunks.
    loaded.prune_withdrawn();

    // 4. Publish (first bring-up only), so watcher events applied during the cold
    //    build below reach the engine instead of piling up. The tier still reports
    //    `Warming` and `find` still answers lexically — an index covering a fraction
    //    of the workspace would answer by omission (see `SemanticSlot::ready`). A
    //    re-warm defers this until after the reconcile (see `install_early`).
    if install_early {
        slot.install(Arc::clone(&loaded));
    }

    // 5. Cold build: only stale/new files are embedded, so a restart from a
    //    persisted store is cheap. Polls `cancelled` between batches. On a re-warm
    //    the engine is not yet installed, so applies during it are deferred (status
    //    `Loading`, still enabled) and drained once it is published.
    let files = engine.files();
    // `started_empty`, not `is_warming`: a warm cut short leaves a partial store
    // with no completion marker, so the next start is warming but only embeds
    // what the previous run did not reach. That is a catch-up, and calling it a
    // cold build would report a fraction of the work as the whole of it.
    let cold = loaded.started_empty();
    let started = std::time::Instant::now();
    // Bring-up: nobody is waiting on it, so it takes the background share
    // and leaves the reserve for whatever query arrives during the build.
    let report = loaded.reconcile(
        files.as_slice(),
        cancelled,
        scout_core::pool::Work::Background,
    );
    // A cancelled warm leaves a partial index, so it must not claim readiness —
    // the next start resumes it (content hashes make that cheap).
    if cancelled() {
        return;
    }
    if !reconcile_latest_membership(slot, engine, &loaded, files.as_slice(), cancelled) {
        return;
    }
    loaded.mark_warm();
    // A re-warm publishes only now — the store covers the workspace again, so the
    // valid marker installs it `Ready` truthfully rather than ahead of the catch-up.
    if !install_early {
        slot.install(Arc::clone(&loaded));
    }
    // A completed build that actually did work. A cancelled one returned above,
    // and the common case — a restart against a valid store, where every hash
    // matches and nothing is embedded or cached — is not a build at all. But a
    // build that served its files from the embedding cache embedded nothing yet is
    // exactly the cheap worktree/re-load the cache exists for, so cache hits count
    // as work: reporting it carries the hit-rate (cacheHitDecile) that measures it.
    if report.built_anything() || report.cache_hits > 0 {
        telemetry.record_index_build(started.elapsed(), &report, cold, worker_limit);
    }

    // 6. From here `find target=semantic` answers natively. Consume any re-warm
    //    request: every one that arrived during this build is fulfilled by it now,
    //    so leaving the flag set would re-warm again after the next eviction with no
    //    new query. A no-op for a first bring-up, where nothing set it.
    slot.take_rewarm_request();
    slot.mark_ready();
}

/// Finish a captured build against current membership and durable full-sync requests.
fn reconcile_latest_membership(
    slot: &SemanticSlot,
    lexical: &LexicalEngine,
    loaded: &SemanticEngine,
    captured: &[String],
    cancelled: &dyn Fn() -> bool,
) -> bool {
    let after = lexical.files();
    if after.as_slice() != captured {
        loaded.reconcile(
            after.as_slice(),
            cancelled,
            scout_core::pool::Work::Background,
        );
        if cancelled() {
            return false;
        }
    }
    while slot.take_full_reconcile() {
        loaded.reconcile(
            lexical.files().as_slice(),
            cancelled,
            scout_core::pool::Work::Background,
        );
        if cancelled() {
            slot.require_full_reconcile();
            return false;
        }
    }
    true
}

impl SemanticWarmer {
    /// Signal the bring-up thread to stop and wait, up to `timeout`, for it to
    /// **finish writing the vectors store** (its final flush, then the `exited`
    /// flag). Returns whether it actually stopped in time.
    ///
    /// Unlike [`stop_and_join`](Self::stop_and_join)'s 2s detach — right for
    /// shutdown, where a stuck download must not block process exit — a same-root
    /// reload cannot install a new warmer on the same store until the old one has
    /// provably stopped writing it, or the two interleave and corrupt it. The
    /// caller refuses the reload when this returns `false`. It waits on the flag,
    /// not the join handle, so the answer survives the handle being consumed and a
    /// retry can re-check.
    pub fn quiesce(&self, timeout: Duration) -> bool {
        {
            let (lock, cvar) = &*self.stop;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            *guard = true;
            cvar.notify_all();
        }
        wait_for_flag(&self.exited, timeout)
    }

    /// Stop the bring-up thread, wait for it (bounded), and do the final flush.
    /// Idempotent — the second call finds no handle and does the flush again,
    /// which `flush_to_disk` makes a no-op on a clean store.
    ///
    /// Called explicitly at shutdown so a build finishing as the connection
    /// closes has enqueued whatever it records *before* telemetry is flushed;
    /// `Drop` then finds nothing left to do.
    pub fn stop_and_join(&self) {
        {
            let (lock, cvar) = &*self.stop;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            *guard = true;
            cvar.notify_all();
        }
        // Bounded join. The thread is usually parked on the flush condvar and
        // stops at once, but it may be inside the model download, where a host
        // that accepts the connection and then stalls leaves a blocking read
        // that cannot see the stop flag until it returns. Joining outright
        // would make an MCP client that closed stdin wait out the body timeout.
        // The tier is opt-in, so that path belongs to whoever enabled it, not an
        // opted-in minority's.
        //
        // Detaching is safe: downloads land in a temp file and are renamed only
        // after verification, so an abandoned one leaves nothing partial behind.
        let taken = self.handle.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(handle) = taken {
            let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
            std::thread::Builder::new()
                .name("scout-semantic-joiner".to_string())
                .spawn(move || {
                    let _ = handle.join();
                    let _ = done_tx.send(());
                })
                .map(|_| ())
                .unwrap_or(());
            let _ = done_rx.recv_timeout(SHUTDOWN_JOIN_TIMEOUT);
        }
        // Final flush after the thread has stopped, so a clean shutdown loses no
        // embeddings applied since the last periodic flush.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if let Some(sem) = self.slot.get() {
                sem.flush_to_disk();
            }
        }));
    }
}

impl Drop for SemanticWarmer {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_sync_survives_a_paused_warmer_snapshot_and_late_engine_install() {
        let _lexical = crate::lexical_test_guard();
        for install_early in [false, true] {
            let root = tempfile::tempdir().unwrap();
            std::fs::create_dir(root.path().join(".git")).unwrap();
            std::fs::write(root.path().join("removed.rs"), "removed needle\n").unwrap();
            std::fs::write(root.path().join("ignored.rs"), "ignored needle\n").unwrap();
            let mut state = crate::state::AppState::prepare(
                root.path(),
                crate::telemetry::Telemetry::init(true),
                crate::feedback::Feedback::disabled(crate::feedback::reasons::NO_ENDPOINT),
                Some(true),
                false,
                &Default::default(),
                None,
                None,
            )
            .unwrap();
            state.pause_watcher_delivery();
            let loaded = Arc::new(SemanticEngine::with_embedder(
                root.path(),
                &root.path().join(".vectors"),
                Box::new(scout_retrieval::FakeEmbedder::new(16)),
                Box::new(scout_retrieval::LineWindowChunker::new(20, 0)),
                "fake",
            ));
            if install_early {
                state.semantic.install(Arc::clone(&loaded));
                assert!(state.semantic.ready().is_none());
            }
            let captured = state.engine.files();
            let (resume, paused) = std::sync::mpsc::channel();
            std::thread::scope(|scope| {
                let state = &state;
                let loaded = &loaded;
                let captured = &captured;
                let worker = scope.spawn(move || {
                    paused.recv().unwrap();
                    loaded.reconcile(
                        captured.as_slice(),
                        &|| false,
                        scout_core::pool::Work::Background,
                    );
                    assert!(reconcile_latest_membership(
                        &state.semantic,
                        &state.engine,
                        loaded,
                        captured.as_slice(),
                        &|| false
                    ));
                    loaded.mark_warm();
                    if !install_early {
                        state.semantic.install(Arc::clone(loaded));
                    }
                    state.semantic.mark_ready();
                });
                // No watcher event enters the gate. Full sync must discover these changes.
                std::fs::write(root.path().join("added.rs"), "added needle\n").unwrap();
                std::fs::remove_file(root.path().join("removed.rs")).unwrap();
                std::fs::write(root.path().join(".gitignore"), "ignored.rs\n").unwrap();
                assert_eq!(state.gate.pending_changes(), 0);
                crate::tools::sync_deadline(
                    state,
                    true,
                    Some(Instant::now() + Duration::from_secs(5)),
                )
                .unwrap();
                resume.send(()).unwrap();
                worker.join().unwrap();
            });
            let answer = state.semantic.ready().unwrap().search("needle", 100);
            assert!(
                answer.matches.iter().any(|hit| hit.path == "added.rs"),
                "{answer:?}"
            );
            assert!(
                answer
                    .matches
                    .iter()
                    .all(|hit| hit.path != "removed.rs" && hit.path != "ignored.rs"),
                "{answer:?}"
            );
        }
    }

    #[test]
    fn full_sync_reasserts_reconciliation_after_a_warmer_consumes_the_early_request() {
        let _lexical = crate::lexical_test_guard();
        for background in [false, true] {
            let root = tempfile::tempdir().unwrap();
            std::fs::create_dir(root.path().join(".git")).unwrap();
            std::fs::write(root.path().join("removed.rs"), "removed needle\n").unwrap();
            std::fs::write(root.path().join("ignored.rs"), "ignored needle\n").unwrap();
            let mut state = crate::state::AppState::prepare(
                root.path(),
                crate::telemetry::Telemetry::init(true),
                crate::feedback::Feedback::disabled(crate::feedback::reasons::NO_ENDPOINT),
                Some(true),
                false,
                &Default::default(),
                None,
                None,
            )
            .unwrap();
            state.pause_watcher_delivery();
            let loaded = Arc::new(SemanticEngine::with_embedder(
                root.path(),
                &root.path().join(".vectors"),
                Box::new(scout_retrieval::FakeEmbedder::new(16)),
                Box::new(scout_retrieval::LineWindowChunker::new(20, 0)),
                "fake",
            ));
            let captured = state.engine.files();
            loaded.reconcile(
                captured.as_slice(),
                &|| false,
                scout_core::pool::Work::Background,
            );
            loaded.mark_warm();
            let (scan_started, scan_pending) = std::sync::mpsc::channel();
            let (finish_scan, scan_resume) = std::sync::mpsc::channel();
            let scan_resume = Mutex::new(scan_resume);
            *state.full_sync_rebuild_hook.lock().unwrap() = Some(Arc::new(move || {
                scan_started.send(()).unwrap();
                scan_resume
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap();
            }));
            std::fs::write(root.path().join("added.rs"), "added needle\n").unwrap();
            std::fs::remove_file(root.path().join("removed.rs")).unwrap();
            std::fs::write(root.path().join(".gitignore"), "ignored.rs\n").unwrap();
            std::thread::scope(|scope| {
                let sync = scope.spawn(|| {
                    crate::tools::sync_deadline(
                        &state,
                        true,
                        Some(Instant::now() + Duration::from_secs(10)),
                    )
                });
                scan_pending.recv_timeout(Duration::from_secs(5)).unwrap();
                // A late warmer consumes the preliminary request before membership changes.
                assert!(reconcile_latest_membership(
                    &state.semantic,
                    &state.engine,
                    &loaded,
                    captured.as_slice(),
                    &|| false
                ));
                assert!(!state.semantic.take_full_reconcile());
                assert!(state.semantic.get().is_none());
                finish_scan.send(()).unwrap();
                sync.join().unwrap().unwrap();
            });
            assert_eq!(state.gate.pending_changes(), 0);
            assert!(state.semantic.get().is_none());
            // Installation follows sync. No watcher event or manual semantic apply follows.
            state.semantic.install(Arc::clone(&loaded));
            state.semantic.mark_ready();
            let paths = if background {
                let flusher = crate::flusher::BackgroundFlusher::start(
                    Arc::clone(&state.gate),
                    Arc::clone(&state.engine),
                    Arc::clone(&state.semantic),
                );
                let deadline = Instant::now() + Duration::from_secs(5);
                let answer = loop {
                    let answer = loaded.search("needle", 100);
                    if answer.matches.iter().any(|hit| hit.path == "added.rs")
                        || Instant::now() >= deadline
                    {
                        break answer;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                };
                drop(flusher);
                answer
                    .matches
                    .into_iter()
                    .map(|hit| hit.path)
                    .collect::<Vec<_>>()
            } else {
                let answer: serde_json::Value = serde_json::from_str(&crate::tools::find(
                    &state,
                    serde_json::json!({"query":"needle","target":"semantic","take":100})
                        .as_object()
                        .cloned(),
                ))
                .unwrap();
                assert_eq!(answer["success"], true, "{answer}");
                answer["data"]["matches"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|hit| hit["path"].as_str().unwrap().to_owned())
                    .collect::<Vec<_>>()
            };
            assert!(paths.iter().any(|path| path == "added.rs"), "{paths:?}");
            assert!(
                paths
                    .iter()
                    .all(|path| path != "removed.rs" && path != "ignored.rs"),
                "{paths:?}"
            );
        }
    }

    /// The quiesce gate primitive: `quiesce` proceeds (`true`) once the worker has
    /// set its `exited` flag, and refuses (`false`) if the flag is not set within
    /// the timeout — which is the same-root reload refusal path.
    #[test]
    fn wait_for_flag_signals_exit_or_times_out() {
        // Already exited → proceed at once.
        assert!(wait_for_flag(
            &AtomicBool::new(true),
            Duration::from_millis(200)
        ));
        // Never exits → refuse after the timeout.
        assert!(!wait_for_flag(
            &AtomicBool::new(false),
            Duration::from_millis(50)
        ));
        // Exits while we wait → proceed.
        let flag = Arc::new(AtomicBool::new(false));
        let setter = Arc::clone(&flag);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(40));
            setter.store(true, Ordering::Release);
        });
        assert!(wait_for_flag(&flag, Duration::from_secs(2)));
    }

    /// A re-warm must **verify** the model is on disk, never fetch it — otherwise a
    /// `find` that triggers re-warm becomes a transitive network call, breaking the
    /// "only `send_feedback` and `load` reach the network" contract. A config
    /// naming a model with no files on disk lands in `Unavailable`, not provisioning.
    #[test]
    fn rewarm_never_downloads_a_missing_model() {
        let _lexical = crate::lexical_test_guard();
        use scout_core::config::ScoutConfig;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let cfg = SemanticConfig {
            enabled: true,
            model: "no-such-test-model".to_string(),
            ..Default::default()
        };
        let slot = SemanticSlot::new(SemanticStatus::Idle);
        let lexical = LexicalEngine::new(
            root,
            ScoutConfig::default(),
            &root.join(".glider/scout/index"),
            scout_core::pool::WorkerPool::new(2),
        );
        let telemetry = crate::telemetry::Telemetry::init(true);
        rewarm(
            &BringUp {
                slot: &slot,
                engine: &lexical,
                cfg: &cfg,
                root,
                vectors_dir: &root.join(".vectors"),
                telemetry: &telemetry,
            },
            scout_core::pool::WorkerPool::new(2),
            &|| false,
        );
        assert!(
            matches!(slot.status(), SemanticStatus::Unavailable(r) if r.contains("model missing")),
            "a missing model degrades, never downloads: {:?}",
            slot.status()
        );
    }
}
