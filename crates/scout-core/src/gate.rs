//! Freshness gate: scout's inversion of the operation gate.
//!
//! Contract (watcher.md scout variant; scout-architecture.md invariant 6):
//! every query drains the pending change set and applies it *before*
//! reading, so a query never observes an index older than the last
//! quiesced write. `indexRevision` bumps only when an apply actually
//! changed something; `sync {full: true}` bumps unconditionally (the
//! reload analog of the shared pipeline's revision rule).

use crate::watcher::Batcher;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

pub struct FreshnessGate {
    batcher: Mutex<Batcher>,
    /// Serializes `apply` calls so two concurrent flushes cannot interleave,
    /// held *separately* from `batcher` so the (arbitrary, possibly slow or
    /// panicking) apply closure never runs while the batcher lock is held —
    /// watcher `offer`s stay unblocked and a panic in apply cannot poison the
    /// batcher. `apply` may safely re-enter `offer`/`pending_changes` (those
    /// take only the batcher lock); it must NOT call a flush method, which
    /// would self-deadlock on this non-reentrant lock.
    apply_lock: Mutex<()>,
    revision: AtomicU64,
    /// Baseline for the two apply clocks below. `Instant` is not atomic, so
    /// they hold milliseconds since this point.
    started: Instant,
    /// When the in-flight apply began, or 0 when none is running.
    ///
    /// Written without taking `apply_lock`, so `server_status` can read it
    /// while an apply holds that lock. That is the whole point: every query
    /// goes through `flush_before_read`, which takes `apply_lock`, so a wedged
    /// apply blocks every call except `server_status` — which reported all
    /// tiers available and answered in tens of milliseconds throughout
    ///. Health that cannot be observed is not health.
    apply_started_ms: AtomicU64,
    /// When the last apply finished, or 0 when none has finished yet.
    last_apply_ms: AtomicU64,
    /// Counts applied batches, including ones that changed no membership.
    ///
    /// `revision` bumps only when membership changes, so a content edit to an
    /// already-indexed file leaves it untouched - while the strict scans read
    /// file contents from disk and would see that edit. A continuation token
    /// keyed on `revision` alone therefore survives an edit it must not survive,
    /// and a resume would skip the edited prefix (issue #256 review).
    applied_batches: AtomicU64,
    /// Counts watcher events accepted, whether or not a batch has flushed yet.
    ///
    /// `applied_batches` only moves once the debounce window closes and an apply
    /// runs. Between the event and that apply the index has not changed, but it is
    /// *about to* - and a continuation token that only watches applies is happy
    /// throughout that window, so a resumed scan can finish and report exhaustive
    /// over a file the pending edit already touched (issue #256 review).
    offered: AtomicU64,
}

/// Stores the apply-start clock and clears it on the way out, including on a
/// panic — an apply that panicked must not look like one still running.
struct ApplyInFlight<'a> {
    gate: &'a FreshnessGate,
}

impl Drop for ApplyInFlight<'_> {
    fn drop(&mut self) {
        self.gate.apply_started_ms.store(0, Ordering::SeqCst);
    }
}

impl FreshnessGate {
    pub fn new(batcher: Batcher) -> Self {
        FreshnessGate {
            batcher: Mutex::new(batcher),
            apply_lock: Mutex::new(()),
            revision: AtomicU64::new(0),
            started: Instant::now(),
            apply_started_ms: AtomicU64::new(0),
            last_apply_ms: AtomicU64::new(0),
            applied_batches: AtomicU64::new(0),
            offered: AtomicU64::new(0),
        }
    }

    /// Millis since `started`, offset by one so 0 can mean "never".
    fn stamp(&self) -> u64 {
        self.started.elapsed().as_millis() as u64 + 1
    }

    fn age_since(&self, stamp: u64) -> Option<Duration> {
        let stamp = stamp.checked_sub(1)?;
        Some(
            self.started
                .elapsed()
                .saturating_sub(Duration::from_millis(stamp)),
        )
    }

    /// Marks an apply as running for as long as the returned guard lives.
    fn mark_apply_in_flight(&self) -> ApplyInFlight<'_> {
        self.apply_started_ms.store(self.stamp(), Ordering::SeqCst);
        ApplyInFlight { gate: self }
    }

    fn mark_apply_completed(&self) {
        self.last_apply_ms.store(self.stamp(), Ordering::SeqCst);
    }

    /// How long the in-flight apply has been running, or `None` when idle.
    ///
    /// Lock-free, so it answers while an apply holds `apply_lock`. A value far
    /// above the batcher's window cap is unambiguous: the apply is stuck.
    pub fn apply_in_flight_for(&self) -> Option<Duration> {
        self.age_since(self.apply_started_ms.load(Ordering::SeqCst))
    }

    /// How long since an apply last completed, or `None` when none has.
    pub fn since_last_apply(&self) -> Option<Duration> {
        self.age_since(self.last_apply_ms.load(Ordering::SeqCst))
    }

    /// How long the open watcher batch has been waiting, from its first event.
    pub fn backlog_age(&self, now: Instant) -> Option<Duration> {
        self.lock_batcher().backlog_age(now)
    }

    /// The debounce window cap: the age past which an open batch is overdue.
    pub fn window_cap(&self) -> Duration {
        self.lock_batcher().window_cap()
    }

    /// Lock the batcher, recovering from a poisoned lock rather than
    /// panicking — a panic elsewhere must not brick the long-running server.
    fn lock_batcher(&self) -> MutexGuard<'_, Batcher> {
        self.batcher.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Record a changed path (called from the watcher callback thread).
    pub fn offer(&self, workspace_relative: String, now: Instant) {
        self.offered.fetch_add(1, Ordering::SeqCst);
        self.lock_batcher().offer(workspace_relative, now);
    }

    /// How many watcher events have been accepted, applied or still queued.
    pub fn offered(&self) -> u64 {
        self.offered.load(Ordering::SeqCst)
    }

    /// The index generation queries report in `meta.indexRevision`.
    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::SeqCst)
    }

    /// How many change batches have been applied, membership-changing or not.
    ///
    /// Anything that must be invalidated by an *edit* - not only by a file
    /// appearing or disappearing - keys on this rather than on `revision`.
    pub fn applied_batches(&self) -> u64 {
        self.applied_batches.load(Ordering::SeqCst)
    }

    /// Watcher backlog size, for `server_status.watcher.pendingChanges`.
    pub fn pending_changes(&self) -> usize {
        self.lock_batcher().pending_count()
    }

    /// Drain the pending set and apply it — regardless of debounce due-ness —
    /// before the caller reads. Returns the revision the caller reads at.
    ///
    /// The whole flush (drain *and* apply) is serialized by `apply_lock` so a
    /// concurrent flush cannot slip between this one's drain and apply and
    /// read a revision that does not yet reflect the drained batch. The
    /// batcher lock is held only for the drain — never across `apply` — so
    /// watcher `offer`s stay unblocked while the (arbitrary) apply runs and a
    /// panic in apply poisons only `apply_lock` (recovered), never the batcher.
    ///
    /// **Drop-on-panic (deliberate):** the batch is drained *before* `apply`
    /// runs, so if `apply` panics the drained paths are dropped, not re-queued.
    /// This is intentional — re-queueing a panic-inducing batch would make
    /// every subsequent flush re-drain it and re-panic (a poison-pill loop),
    /// which is worse than losing one batch. The cost is that a *new* file
    /// whose apply panicked stays invisible to the fuzzy/new-file path until a
    /// later event re-triggers a flush; the strict/already-indexed path is
    /// unaffected because it stat-validates candidates against disk (invariant
    /// 6). `apply` returns whether it changed the index; the engine's apply is
    /// total (it falls back to a full re-walk rather than failing).
    pub fn flush_before_read<F>(&self, apply: F) -> u64
    where
        F: FnOnce(Vec<String>) -> bool,
    {
        let _apply_guard = self.apply_lock.lock().unwrap_or_else(|e| e.into_inner());
        let paths = {
            let mut batcher = self.lock_batcher();
            if batcher.pending_count() == 0 {
                return self.revision.load(Ordering::SeqCst);
            }
            batcher.drain()
        };
        let _in_flight = self.mark_apply_in_flight();
        self.applied_batches.fetch_add(1, Ordering::SeqCst);
        if apply(paths) {
            self.revision.fetch_add(1, Ordering::SeqCst);
        }
        self.mark_apply_completed();
        self.revision.load(Ordering::SeqCst)
    }

    /// A deadline includes admission to the freshness gate. Failed applies retain their batch.
    pub fn flush_with_deadline<F>(&self, deadline: Option<Instant>, apply: F) -> Result<u64, String>
    where
        F: FnOnce(Vec<String>) -> Result<bool, String>,
    {
        let _guard = self.lock_apply_deadline(deadline)?;
        let paths = {
            let mut batcher = self.lock_batcher();
            if batcher.pending_count() == 0 {
                return Ok(self.revision());
            }
            batcher.drain()
        };
        let retained = paths.clone();
        let _in_flight = self.mark_apply_in_flight();
        match apply(paths) {
            Ok(changed) => {
                self.applied_batches.fetch_add(1, Ordering::SeqCst);
                if changed {
                    self.revision.fetch_add(1, Ordering::SeqCst);
                }
                self.mark_apply_completed();
                Ok(self.revision())
            }
            Err(error) => {
                let mut batcher = self.lock_batcher();
                for path in retained {
                    batcher.offer(path, Instant::now());
                }
                Err(error)
            }
        }
    }
    fn lock_apply_deadline(&self, deadline: Option<Instant>) -> Result<MutexGuard<'_, ()>, String> {
        loop {
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                return Err("The freshness gate deadline expired. Retry the operation.".into());
            }
            match self.apply_lock.try_lock() {
                Ok(guard) => return Ok(guard),
                Err(std::sync::TryLockError::Poisoned(error)) => return Ok(error.into_inner()),
                Err(std::sync::TryLockError::WouldBlock) => {
                    if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                        return Err(
                            "The freshness gate deadline expired. Retry sync for this root.".into(),
                        );
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        }
    }
    /// Publish a rescan only when its staged membership is complete.
    pub fn rebuild_with_deadline<F>(
        &self,
        deadline: Option<Instant>,
        rebuild: F,
    ) -> Result<u64, String>
    where
        F: FnOnce() -> Result<(), String>,
    {
        let _guard = self.lock_apply_deadline(deadline)?;
        let _in_flight = self.mark_apply_in_flight();
        rebuild()?;
        self.applied_batches.fetch_add(1, Ordering::SeqCst);
        self.mark_apply_completed();
        Ok(self.revision.fetch_add(1, Ordering::SeqCst) + 1)
    }

    /// Background flush: only when the debounce window says the batch is due.
    /// `None` when nothing was due. Same lock discipline as `flush_before_read`.
    pub fn flush_if_due<F>(&self, now: Instant, apply: F) -> Option<u64>
    where
        F: FnOnce(Vec<String>) -> bool,
    {
        let _apply_guard = self.apply_lock.lock().unwrap_or_else(|e| e.into_inner());
        let paths = {
            let mut batcher = self.lock_batcher();
            if !batcher.due(now) {
                return None;
            }
            batcher.drain()
        };
        let _in_flight = self.mark_apply_in_flight();
        self.applied_batches.fetch_add(1, Ordering::SeqCst);
        if apply(paths) {
            self.revision.fetch_add(1, Ordering::SeqCst);
        }
        self.mark_apply_completed();
        Some(self.revision.load(Ordering::SeqCst))
    }

    /// Run a full rebuild (a walk that supersedes the pending set) while holding
    /// the apply lock, so a concurrent background or query flush cannot slip in
    /// and overwrite the fresh membership with an older snapshot. Bumps the
    /// revision unconditionally (the "reload bumps unconditionally" rule) and
    /// returns it.
    pub fn rebuild_under_lock<F>(&self, rebuild: F) -> u64
    where
        F: FnOnce(),
    {
        let _apply_guard = self.apply_lock.lock().unwrap_or_else(|e| e.into_inner());
        // A full rebuild is the longest thing that holds the apply lock, so it
        // is the one most worth reporting as in flight.
        let _in_flight = self.mark_apply_in_flight();
        rebuild();
        self.applied_batches.fetch_add(1, Ordering::SeqCst);
        self.mark_apply_completed();
        self.revision.fetch_add(1, Ordering::SeqCst) + 1
    }
}

impl Default for FreshnessGate {
    fn default() -> Self {
        FreshnessGate::new(Batcher::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn failed_deadline_apply_retains_the_batch_and_revision() {
        let gate = FreshnessGate::default();
        gate.offer("a.rs".into(), Instant::now());
        assert!(
            gate.flush_with_deadline(Some(Instant::now() - Duration::from_millis(1)), |_| Ok(
                true
            ))
            .is_err()
        );
        assert_eq!(gate.pending_changes(), 1);
        assert_eq!(gate.revision(), 0);
        assert!(
            gate.flush_with_deadline(None, |_| Err("walk failed".into()))
                .is_err()
        );
        assert_eq!(gate.pending_changes(), 1);
        assert!(
            gate.rebuild_with_deadline(None, || Err("walk failed".into()))
                .is_err()
        );
        assert_eq!(gate.revision(), 0);
        gate.flush_with_deadline(None, |paths| {
            assert_eq!(paths, vec!["a.rs"]);
            Ok(true)
        })
        .unwrap();
        assert_eq!(gate.pending_changes(), 0);
        assert_eq!(gate.revision(), 1);
    }

    #[test]
    fn apply_panic_does_not_brick_the_gate_and_drops_that_batch() {
        // A panic inside the caller-supplied apply must not poison the gate:
        // the long-running server has to keep ingesting and answering. The
        // drained batch is deliberately dropped (not re-queued) on panic —
        // this test pins BOTH properties so a future re-queue change is a
        // visible, intentional behavior change here.
        let gate = Arc::new(FreshnessGate::default());
        gate.offer("src/a.rs".into(), Instant::now());

        let g = Arc::clone(&gate);
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            g.flush_before_read(|_paths| panic!("apply blew up"));
        }));
        assert!(
            panicked.is_err(),
            "the apply panic propagates to its caller"
        );

        // src/a.rs was drained before the panic and is NOT re-queued (drop-on-
        // panic, by design — see flush_before_read docs). So it is gone from
        // pending, and a later flush must NOT see it.
        assert_eq!(
            gate.pending_changes(),
            0,
            "the drained batch is not re-queued on panic"
        );

        // The gate is still usable: a fresh offer + flush works, and only the
        // new path is applied (src/a.rs stays lost, confirming the drop).
        gate.offer("src/b.rs".into(), Instant::now());
        let mut applied = Vec::new();
        let rev = gate.flush_before_read(|paths| {
            applied.extend(paths);
            true
        });
        assert_eq!(
            applied,
            vec!["src/b.rs".to_string()],
            "only the post-panic offer applies; a.rs was dropped"
        );
        assert_eq!(rev, 1, "revision advances normally after recovery");
        assert_eq!(gate.pending_changes(), 0);
    }

    #[test]
    fn concurrent_flushes_serialize_without_losing_or_duplicating_updates() {
        // Pins goal 3 of the apply_lock rework: many threads offering and
        // flushing concurrently never deadlock, never lose an offered path,
        // and never apply one twice. (Exact revision is interleaving-dependent
        // — a flush may drain several paths at once — so we assert the applied
        // *set*, not the count.)
        use std::collections::HashSet;
        use std::thread;

        let gate = Arc::new(FreshnessGate::default());
        let applied = Arc::new(Mutex::new(Vec::<String>::new()));
        let n = 16;

        let handles: Vec<_> = (0..n)
            .map(|i| {
                let g = Arc::clone(&gate);
                let sink = Arc::clone(&applied);
                thread::spawn(move || {
                    let path = format!("src/f{i}.rs");
                    g.offer(path, Instant::now());
                    g.flush_before_read(|paths| {
                        let changed = !paths.is_empty();
                        sink.lock().unwrap().extend(paths);
                        changed
                    });
                })
            })
            .collect();
        for h in handles {
            h.join().expect("no thread panicked or deadlocked");
        }

        // A final flush mops up anything a racing offer left pending.
        let sink = Arc::clone(&applied);
        gate.flush_before_read(|paths| {
            let changed = !paths.is_empty();
            sink.lock().unwrap().extend(paths);
            changed
        });

        let applied = applied.lock().unwrap();
        let unique: HashSet<&String> = applied.iter().collect();
        let expected: HashSet<String> = (0..n).map(|i| format!("src/f{i}.rs")).collect();
        assert_eq!(
            applied.len(),
            n,
            "each offered path applied exactly once (no duplicates)"
        );
        assert_eq!(
            unique,
            expected.iter().collect(),
            "every offered path was applied exactly once (no lost updates)"
        );
        assert_eq!(gate.pending_changes(), 0);
    }

    /// The whole point of issue #273: a wedged apply holds `apply_lock`, so
    /// every query blocks on it and `server_status` is the one call that still
    /// answers. It must be able to see the wedge without taking that lock.
    #[test]
    fn a_running_apply_is_observable_while_it_holds_the_lock() {
        use std::sync::atomic::AtomicBool;
        use std::thread;

        let gate = Arc::new(FreshnessGate::default());
        assert!(
            gate.apply_in_flight_for().is_none(),
            "no apply is running yet"
        );
        assert!(gate.since_last_apply().is_none(), "none has completed yet");

        gate.offer("src/a.rs".into(), Instant::now());
        let release = Arc::new(AtomicBool::new(false));

        let g = Arc::clone(&gate);
        let r = Arc::clone(&release);
        let applying = thread::spawn(move || {
            g.flush_before_read(|_paths| {
                while !r.load(Ordering::SeqCst) {
                    thread::sleep(Duration::from_millis(5));
                }
                true
            });
        });

        // Wait for the apply to be in flight, which is exactly the state that
        // used to be invisible.
        let mut in_flight = None;
        for _ in 0..400 {
            in_flight = gate.apply_in_flight_for();
            if in_flight.is_some() {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            in_flight.is_some(),
            "a running apply must report itself in flight"
        );

        // Reading these took no lock, so they answered while the apply held it.
        assert_eq!(gate.pending_changes(), 0);

        release.store(true, Ordering::SeqCst);
        applying.join().expect("apply thread finished");

        assert!(
            gate.apply_in_flight_for().is_none(),
            "the clock clears when the apply finishes"
        );
        assert!(
            gate.since_last_apply().is_some(),
            "a completed apply is recorded"
        );
    }

    #[test]
    fn a_panicking_apply_does_not_look_like_one_still_running() {
        let gate = Arc::new(FreshnessGate::default());
        gate.offer("src/a.rs".into(), Instant::now());

        let g = Arc::clone(&gate);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            g.flush_before_read(|_| panic!("apply blew up"));
        }));

        assert!(
            gate.apply_in_flight_for().is_none(),
            "the in-flight clock clears on panic, or a dead apply reads as a live one forever"
        );
    }

    #[test]
    fn backlog_age_grows_with_the_open_batch_and_clears_on_drain() {
        let gate = FreshnessGate::new(Batcher::new(
            Duration::from_millis(250),
            Duration::from_secs(2),
        ));
        let t0 = Instant::now();

        assert!(
            gate.backlog_age(t0).is_none(),
            "no open batch, so no backlog age"
        );

        gate.offer("a.rs".into(), t0);
        let age = gate
            .backlog_age(t0 + Duration::from_secs(90))
            .expect("an open batch has an age");
        assert!(
            age >= Duration::from_secs(90),
            "a backlog frozen for 90s must not read as fresh: {age:?}"
        );
        assert_eq!(gate.window_cap(), Duration::from_secs(2));

        gate.flush_before_read(|_| true);
        assert!(
            gate.backlog_age(t0 + Duration::from_secs(90)).is_none(),
            "a drained batch has no age"
        );
    }

    #[test]
    fn query_after_pending_change_sees_new_revision() {
        let gate = FreshnessGate::default();
        let before = gate.revision();
        gate.offer("src/main.rs".into(), Instant::now());

        let mut applied = Vec::new();
        let rev = gate.flush_before_read(|paths| {
            applied.extend(paths);
            true // the apply changed the index
        });

        assert_eq!(applied, vec!["src/main.rs".to_string()]);
        assert_eq!(
            rev,
            before + 1,
            "revision bumps when the apply changed something"
        );
        assert_eq!(gate.pending_changes(), 0);
    }

    #[test]
    fn revision_unchanged_when_flush_is_noop() {
        let gate = FreshnessGate::default();
        let before = gate.revision();
        gate.offer("src/main.rs".into(), Instant::now());

        let rev = gate.flush_before_read(|_paths| false); // nothing actually changed
        assert_eq!(rev, before, "no-op apply leaves the revision untouched");

        let rev = gate.flush_before_read(|_| panic!("nothing pending; apply must not run"));
        assert_eq!(rev, before);
    }

    #[test]
    fn background_flush_respects_debounce() {
        let gate = FreshnessGate::new(Batcher::new(
            Duration::from_millis(250),
            Duration::from_secs(2),
        ));
        let t0 = Instant::now();
        gate.offer("a.rs".into(), t0);

        assert_eq!(
            gate.flush_if_due(t0 + Duration::from_millis(100), |_| true),
            None
        );
        let rev = gate.flush_if_due(t0 + Duration::from_millis(300), |_| true);
        assert_eq!(rev, Some(1));
    }

    #[test]
    fn rebuild_under_lock_runs_and_bumps_unconditionally() {
        let gate = FreshnessGate::default();
        let mut ran = false;
        let r1 = gate.rebuild_under_lock(|| ran = true);
        assert!(ran, "the rebuild closure runs");
        let r2 = gate.rebuild_under_lock(|| {});
        assert_eq!(
            r2,
            r1 + 1,
            "full rebuild bumps even with no observed changes"
        );
    }

    #[test]
    fn rebuild_under_lock_serializes_with_flush() {
        use std::sync::atomic::AtomicBool;
        use std::thread;

        // A rebuild holds the apply lock for a beat; a concurrent flush must not
        // interleave — its apply may only run before or after the rebuild, never
        // while the rebuild is mutating membership (the sync-race fix).
        let gate = Arc::new(FreshnessGate::default());
        let in_rebuild = Arc::new(AtomicBool::new(false));
        let overlapped = Arc::new(AtomicBool::new(false));

        let g = Arc::clone(&gate);
        let ir = Arc::clone(&in_rebuild);
        let rebuild = thread::spawn(move || {
            g.rebuild_under_lock(|| {
                ir.store(true, Ordering::SeqCst);
                thread::sleep(Duration::from_millis(80));
                ir.store(false, Ordering::SeqCst);
            });
        });

        thread::sleep(Duration::from_millis(20)); // let the rebuild take the lock
        gate.offer("a.rs".into(), Instant::now());
        let ir2 = Arc::clone(&in_rebuild);
        let ov = Arc::clone(&overlapped);
        gate.flush_before_read(|_| {
            if ir2.load(Ordering::SeqCst) {
                ov.store(true, Ordering::SeqCst);
            }
            true
        });

        rebuild.join().unwrap();
        assert!(
            !overlapped.load(Ordering::SeqCst),
            "flush apply ran while the rebuild held the lock"
        );
    }
}
