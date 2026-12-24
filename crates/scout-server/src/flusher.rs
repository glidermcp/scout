//! Background index flush: applies debounce-due watcher batches off the
//! query's latency path.
//!
//! The freshness gate still applies pending changes on demand before every
//! read (invariant 6), so results never depend on this thread — it only moves
//! the walk into the debounce quiet period so a query after an edit does not
//! pay for it. Both flush paths take the gate's `apply_lock` for the *lexical*
//! apply, so background and query flushes never interleave a drain/apply. The
//! semantic apply runs after that lock is released (see `state::apply_semantic`):
//! it is eventually-consistent and re-reads from disk, and embedding a large
//! batch under the gate lock would stall every other query's flush.

use crate::state::{SemanticSlot, apply_lexical, apply_semantic};
use crate::warmer::wait_for_flag;
use scout_core::gate::FreshnessGate;
use scout_lexical::LexicalEngine;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// How often the thread checks whether the batch is due. Finer than the
/// watcher's 250 ms debounce, so a settled batch is applied promptly; the
/// debounce + 2 s cap (see `scout_core::watcher`) pace the actual walks.
const TICK: Duration = Duration::from_millis(200);

/// Owns the flush thread; dropping it stops and joins the thread (RAII, like
/// `WorkspaceWatcher`).
pub struct BackgroundFlusher {
    stop: Arc<(Mutex<bool>, Condvar)>,
    /// Set by the thread as its last act, so a same-root reload can confirm this
    /// writer has stopped touching the vectors store before a new one opens it —
    /// the flusher's `apply_semantic` writes that store just as the warmer does.
    /// Same shape as [`crate::warmer::SemanticWarmer`]'s `exited`.
    exited: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
    /// False after a replacement drain. The lexical loop keeps its watcher service.
    semantic_admission: Arc<Mutex<bool>>,
}

impl BackgroundFlusher {
    pub fn start(
        gate: Arc<FreshnessGate>,
        engine: Arc<LexicalEngine>,
        semantic: Arc<SemanticSlot>,
    ) -> BackgroundFlusher {
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let stop_thread = Arc::clone(&stop);
        let exited = Arc::new(AtomicBool::new(false));
        let exited_thread = Arc::clone(&exited);
        let semantic_admission = Arc::new(Mutex::new(true));
        let admission = Arc::clone(&semantic_admission);
        let handle = std::thread::Builder::new()
            .name("scout-flusher".to_string())
            .spawn(move || {
                let (lock, cvar) = &*stop_thread;
                loop {
                    // Wait up to TICK, waking early when stop is signaled.
                    let should_stop = {
                        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                        if *guard {
                            true
                        } else {
                            let (guard, _timeout) = cvar
                                .wait_timeout(guard, TICK)
                                .unwrap_or_else(|e| e.into_inner());
                            *guard
                        }
                    };
                    if should_stop {
                        break;
                    }
                    // Apply any due batch. A panic in apply drops its (already
                    // drained) batch; the thread must survive to keep the index
                    // warm, so contain it here.
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        // Keep the batch whenever the tier is configured, and let
                        // `apply_semantic` re-read the slot afterwards: the tier
                        // may be installed between this drain and the apply, and
                        // a batch is handed out only once.
                        let keep = semantic.is_enabled();
                        let mut drained: Vec<String> = Vec::new();
                        let mut membership_changed = false;
                        gate.flush_if_due(Instant::now(), |paths| {
                            if keep {
                                drained = paths.clone();
                            }
                            membership_changed = apply_lexical(&engine, paths);
                            membership_changed
                        });
                        // Embed after the gate lock is released, so a big batch
                        // never stalls a query's freshness flush. This is also
                        // where paths deferred by non-semantic routes get picked up.
                        let admitted = admission.lock().unwrap_or_else(|e| e.into_inner());
                        if *admitted {
                            apply_semantic(
                                &engine,
                                &semantic,
                                &drained,
                                membership_changed,
                                scout_core::pool::Work::Background,
                            );
                        }
                    }));
                }
                // Last act: publish that this thread has stopped applying (and so
                // writing the vectors store). Release pairs with the Acquire load
                // in `wait_for_flag`.
                exited_thread.store(true, Ordering::Release);
            })
            .expect("spawn scout-flusher thread");
        BackgroundFlusher {
            stop,
            exited,
            handle: Some(handle),
            semantic_admission,
        }
    }

    /// Freeze semantic writes without stopping lexical updates after a refused load.
    pub fn pause_semantic(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            match self.semantic_admission.try_lock() {
                Ok(mut admitted) => {
                    *admitted = false;
                    return true;
                }
                Err(std::sync::TryLockError::Poisoned(error)) => {
                    *error.into_inner() = false;
                    return true;
                }
                Err(std::sync::TryLockError::WouldBlock) => {
                    if Instant::now() >= deadline {
                        return false;
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        }
    }

    /// Signal stop and wait, up to `timeout`, for the thread to stop applying —
    /// mirrors [`crate::warmer::SemanticWarmer::quiesce`]. Returns whether it
    /// stopped in time. Does not join the handle (that is `Drop`'s job), so it can
    /// be observed through a shared reference and re-checked on a reload retry.
    pub fn quiesce(&self, timeout: Duration) -> bool {
        {
            let (lock, cvar) = &*self.stop;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            *guard = true;
            cvar.notify_all();
        }
        wait_for_flag(&self.exited, timeout)
    }
}

impl Drop for BackgroundFlusher {
    fn drop(&mut self) {
        {
            let (lock, cvar) = &*self.stop;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            *guard = true;
            cvar.notify_all();
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use scout_core::config::ScoutConfig;
    use std::fs;

    #[test]
    fn background_flush_applies_a_due_batch_and_stops_on_drop() {
        let _lexical = crate::lexical_test_guard();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("keep.rs"), "k").unwrap();

        let config = ScoutConfig {
            frecency: false,
            ..Default::default()
        };
        let engine = Arc::new(LexicalEngine::new(
            root,
            config,
            &root.join(".glider/scout/index"),
            scout_core::pool::WorkerPool::new(4),
        ));
        let _ = engine.files(); // prime membership = [keep.rs]
        let gate = Arc::new(FreshnessGate::default());

        // A new file appears and the watcher offers it to the gate.
        fs::write(root.join("new.rs"), "n").unwrap();
        let before = gate.revision();
        gate.offer("new.rs".to_string(), Instant::now());

        let flusher = BackgroundFlusher::start(
            Arc::clone(&gate),
            Arc::clone(&engine),
            Arc::new(crate::state::SemanticSlot::new(
                crate::state::SemanticStatus::Disabled,
            )),
        );

        // Within a couple debounce+tick cycles the background flush applies it,
        // off the query path (no query ran).
        let deadline = Instant::now() + Duration::from_secs(5);
        while gate.revision() == before && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(25));
        }

        assert!(
            gate.revision() > before,
            "background flush bumped the revision without a query"
        );
        assert!(
            engine.files().contains(&"new.rs".to_string()),
            "the new file was applied to membership in the background"
        );

        drop(flusher); // stops and joins the thread (must not hang)
    }

    #[test]
    fn quiesce_confirms_the_flusher_stopped() {
        let _lexical = crate::lexical_test_guard();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("f.rs"), "f").unwrap();
        let engine = Arc::new(LexicalEngine::new(
            root,
            ScoutConfig::default(),
            &root.join(".glider/scout/index"),
            scout_core::pool::WorkerPool::new(2),
        ));
        let flusher = BackgroundFlusher::start(
            Arc::new(FreshnessGate::default()),
            engine,
            Arc::new(crate::state::SemanticSlot::new(
                crate::state::SemanticStatus::Disabled,
            )),
        );
        // A flusher parked on its tick stops well within the budget, so a reload
        // that quiesces it before reusing the store proceeds rather than refuses.
        assert!(
            flusher.quiesce(Duration::from_secs(5)),
            "the flusher quiesced and set its exited flag"
        );
    }
}
