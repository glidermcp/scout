//! A process-wide bound on how many threads scout runs for parallel work.
//!
//! `LoadLevel::workers()` answers "how many workers may *this* operation use",
//! which is not the same question the setting is asked. Handing every operation
//! that number independently means a 24-worker embedding build and a 24-worker
//! exhaustive query add up to 48 on a 32-core machine, and concurrent queries
//! multiply it further — so the setting would bound nothing and the headroom it
//! exists to leave would not be left. The permits here are the shared allowance
//! both tiers draw from.
//!
//! Standalone engines retain the legacy nonblocking single-worker fallback.
//! The root-set coordinator enables bounded admission. All sequential and
//! parallel operations then reserve permits from the same process allowance.
//! Waiting operations observe cancellation and an absolute deadline. Eligible
//! waiters enter in order; interactive work can use the background reserve.
//! Resizing preserves existing leases and admits new work within the new limit.
//! Dependency-owned search and matrix pools remain outside this allowance.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};

/// What an operation is for, which decides how much of the pool it may take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Work {
    /// A caller is waiting for this answer right now.
    Interactive,
    /// Work with no caller waiting: the embedding build and its incremental
    /// re-embeds. It may use the machine, but never all of it.
    Background,
}

/// The shared worker allowance.
pub struct WorkerPool {
    available: Mutex<usize>,
    bounded: AtomicBool,
    changed: Condvar,
    tickets: AtomicU64,
    queue: Mutex<std::collections::VecDeque<(u64, Work)>>,
    capacity: AtomicUsize,
    leased: AtomicUsize,
    /// Workers background work may never take, so an interactive query always
    /// finds more than the sequential floor.
    reserved_for_interactive: AtomicUsize,
}

impl WorkerPool {
    /// A pool granting at most `capacity` workers across all concurrent
    /// operations. Capacity is clamped to at least one.
    pub fn new(capacity: usize) -> Arc<WorkerPool> {
        let capacity = capacity.max(1);
        Arc::new(WorkerPool {
            available: Mutex::new(capacity),
            bounded: AtomicBool::new(false),
            changed: Condvar::new(),
            tickets: AtomicU64::new(0),
            queue: Mutex::new(Default::default()),
            capacity: AtomicUsize::new(capacity),
            leased: AtomicUsize::new(0),
            // A quarter, which is enough to keep an exhaustive scan inside its
            // budget on a large workspace while leaving the build most of the
            // machine.
            //
            // Never fewer than two, because a quarter alone leaves small hosts
            // exactly where they started: a 4-core laptop at the default `high`
            // load has capacity 3, a quarter of that is one, background takes
            // the other two, and an arriving query lands on the single-worker
            // floor — the starvation this reserve exists to end, with a reserve
            // reported that bought nothing.
            //
            // Never more than `capacity - 1` either, so background keeps a
            // worker of the pool rather than being pushed onto the floor.
            //
            // At capacity 1-2 the two bounds cannot both hold; `capacity - 1`
            // wins and a query there really does get the floor. Two workers do
            // not split three ways. `reserved_for_interactive` reports what was
            // actually set, so `server_status` states that rather than a
            // guarantee the host cannot keep.
            reserved_for_interactive: AtomicUsize::new(
                capacity
                    .div_ceil(4)
                    .max(2)
                    .min(capacity.saturating_sub(1))
                    .max(1),
            ),
        })
    }

    /// Bound sequential fallback paths as well as parallel leases in a root coordinator.
    pub fn bound_sequential_paths(&self) {
        self.bounded.store(true, Ordering::Release);
    }

    /// New work observes the published policy. Existing leases finish at their captured allowance.
    pub fn resize(&self, capacity: usize) {
        let capacity = capacity.max(1);
        let mut available = self
            .available
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        self.capacity.store(capacity, Ordering::Release);
        self.reserved_for_interactive.store(
            capacity
                .div_ceil(4)
                .max(2)
                .min(capacity.saturating_sub(1))
                .max(1),
            Ordering::Release,
        );
        *available = capacity.saturating_sub(self.leased.load(Ordering::Acquire));
        self.changed.notify_all();
    }

    /// The configured allowance, for reporting.
    pub fn capacity(&self) -> usize {
        self.capacity.load(Ordering::Acquire)
    }

    /// Workers that background work can never hold.
    pub fn reserved_for_interactive(&self) -> usize {
        self.reserved_for_interactive.load(Ordering::Acquire)
    }

    /// The most workers a lease of this kind can ever be granted.
    ///
    /// Anything sized from the worker count has to use this, not
    /// [`capacity`](Self::capacity): background work is capped at the pool
    /// minus the reserve, so sizing its batches from the full capacity hands
    /// one worker the work of three. On a 4-core host at `high` that is a
    /// 48-file batch embedded serially under the apply lock, tripling both the
    /// lock hold and the gap between cancellation checks.
    pub fn share_for(&self, work: Work) -> usize {
        match work {
            Work::Interactive => self.capacity(),
            // At most the reserve is withheld, and the floor guarantees one.
            Work::Background => self
                .capacity()
                .saturating_sub(self.reserved_for_interactive())
                .max(1),
        }
    }

    /// Active workers can exceed a new lower policy until existing leases finish.
    pub fn active_workers(&self) -> usize {
        self.leased.load(Ordering::Acquire)
    }

    /// Wait for bounded admission until cancellation or the caller's deadline.
    pub fn lease_until(
        self: &Arc<Self>,
        want: usize,
        work: Work,
        deadline: Option<std::time::Instant>,
        cancel: &dyn Fn() -> bool,
    ) -> Option<WorkerLease> {
        let mut available = self
            .available
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let ticket = self.tickets.fetch_add(1, Ordering::Relaxed);
        self.queue
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push_back((ticket, work));
        loop {
            if cancel() || deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
                self.queue
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .retain(|(id, _)| *id != ticket);
                self.changed.notify_all();
                return None;
            }
            let ceiling = match work {
                Work::Interactive => *available,
                Work::Background if self.capacity() == 1 => *available,
                Work::Background => available.saturating_sub(self.reserved_for_interactive()),
            };
            let first = self
                .queue
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .iter()
                .find(|(_, work)| match work {
                    Work::Interactive => *available > 0,
                    Work::Background => {
                        self.capacity() == 1 && *available > 0
                            || *available > self.reserved_for_interactive()
                    }
                })
                .map(|(id, _)| *id);
            if ceiling > 0 && first == Some(ticket) {
                let granted = want.max(1).min(ceiling);
                *available -= granted;
                self.leased.fetch_add(granted, Ordering::AcqRel);
                self.queue
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .retain(|(id, _)| *id != ticket);
                self.changed.notify_all();
                return Some(WorkerLease {
                    pool: Arc::clone(self),
                    granted,
                });
            }
            let wait = deadline.map_or(std::time::Duration::from_millis(10), |deadline| {
                deadline
                    .saturating_duration_since(std::time::Instant::now())
                    .min(std::time::Duration::from_millis(10))
            });
            available = self
                .changed
                .wait_timeout(available, wait)
                .unwrap_or_else(|error| error.into_inner())
                .0;
        }
    }

    /// Take up to `want` workers for interactive work.
    pub fn lease(self: &Arc<Self>, want: usize) -> WorkerLease {
        self.lease_for(want, Work::Interactive)
    }

    /// Take up to `want` workers for background work, leaving the interactive
    /// reserve untouched.
    pub fn lease_background(self: &Arc<Self>, want: usize) -> WorkerLease {
        self.lease_for(want, Work::Background)
    }

    /// Take up to `want` workers. Returns a lease that gives them back when
    /// dropped. Bounded coordinators wait; standalone engines retain a one-worker floor.
    ///
    /// Background work stops at the reserve. Without that, the embedding build
    /// asks for one worker per file in its batch, empties the pool, and every
    /// query arriving during the build falls to the single-worker floor below —
    /// which is how an exhaustive scan that covers a 47,663-file workspace in
    /// 0.46 s warm covered 1.4 % of it in 17.6 s during the first-run build
    /// (scout roadmap N4). The floor is a safety net for a busy machine, not a
    /// budget for minutes of interactive work.
    pub fn lease_for(self: &Arc<Self>, want: usize, work: Work) -> WorkerLease {
        if self.bounded.load(Ordering::Acquire) {
            return self
                .lease_until(want, work, None, &|| false)
                .expect("uncanceled admission");
        }
        let want = want.max(1);
        let granted = {
            let mut available = self.available.lock().unwrap_or_else(|e| e.into_inner());
            let ceiling = match work {
                Work::Interactive => *available,
                Work::Background => available.saturating_sub(self.reserved_for_interactive()),
            };
            let take = want.min(ceiling);
            if take == 0 {
                // Nothing this operation may take: proceed single-threaded
                // rather than wait. This deliberately overshoots capacity by one
                // so that no operation can be starved to a halt.
                0
            } else {
                *available -= take;
                self.leased.fetch_add(take, Ordering::AcqRel);
                take
            }
        };
        WorkerLease {
            pool: Arc::clone(self),
            granted,
        }
    }
}

/// Workers borrowed from a [`WorkerPool`], returned on drop.
pub struct WorkerLease {
    pool: Arc<WorkerPool>,
    /// Permits actually taken. Zero means the pool was empty and this operation
    /// runs single-threaded on borrowed-from-nobody time.
    granted: usize,
}

impl WorkerLease {
    /// How many workers to actually run. Always at least one.
    pub fn workers(&self) -> usize {
        self.granted.max(1)
    }
}

impl Drop for WorkerLease {
    fn drop(&mut self) {
        if self.granted == 0 {
            return;
        }
        let mut available = self
            .pool
            .available
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let active = self
            .pool
            .leased
            .fetch_sub(self.granted, Ordering::AcqRel)
            .saturating_sub(self.granted);
        *available = self.pool.capacity().saturating_sub(active);
        self.pool.changed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_admission_honors_deadline_and_lower_policy() {
        let pool = WorkerPool::new(2);
        pool.bound_sequential_paths();
        let active = pool.lease(2);
        pool.resize(1);
        assert_eq!(pool.active_workers(), 2);
        assert_eq!(pool.capacity(), 1);
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(20);
        assert!(
            pool.lease_until(1, Work::Interactive, Some(deadline), &|| false)
                .is_none()
        );
        assert!(
            pool.lease_until(1, Work::Interactive, None, &|| true)
                .is_none()
        );
        drop(active);
        let next = pool
            .lease_until(4, Work::Interactive, None, &|| false)
            .unwrap();
        assert_eq!(next.workers(), 1);
    }

    #[test]
    fn a_lease_takes_what_it_asks_for_and_gives_it_back() {
        let pool = WorkerPool::new(8);
        {
            let lease = pool.lease(5);
            assert_eq!(lease.workers(), 5);
            assert_eq!(*pool.available.lock().unwrap(), 3);
        }
        assert_eq!(
            *pool.available.lock().unwrap(),
            8,
            "the lease returns its permits when dropped"
        );
    }

    #[test]
    fn concurrent_leases_share_one_allowance_rather_than_each_getting_it() {
        // The defect this exists to prevent: a build and a query each taking the
        // full level, so the configured allowance bounds nothing.
        let pool = WorkerPool::new(24);
        let build = pool.lease(24);
        let query = pool.lease(24);
        assert_eq!(build.workers(), 24);
        assert_eq!(
            query.workers(),
            1,
            "a second operation gets the sequential floor, not another 24"
        );
        assert!(
            build.workers() + query.workers() <= pool.capacity() + 1,
            "aggregate stays at capacity plus the one-worker floor"
        );
    }

    /// The N4 defect: the embedding build asks for one worker per file in its
    /// batch, so an unrestricted background lease empties the pool and every
    /// query arriving during the build falls to the single-worker floor.
    #[test]
    fn a_background_build_cannot_starve_an_interactive_query() {
        let pool = WorkerPool::new(24);
        // What the embedder asks for: far more than the machine has.
        let build = pool.lease_background(5_000);

        let query = pool.lease(24);
        assert!(
            query.workers() >= pool.reserved_for_interactive(),
            "a query during a build got {} workers, less than the {} reserved",
            query.workers(),
            pool.reserved_for_interactive()
        );
        assert!(
            query.workers() > 1,
            "the sequential floor is a safety net, not a budget for a query"
        );
        // The build still gets most of the machine.
        assert!(build.workers() >= pool.capacity() / 2);
        assert!(build.workers() + query.workers() <= pool.capacity() + 1);
    }

    /// The reserve exists to protect callers, so it must not throttle one.
    ///
    /// A query drains through the freshness gate before it answers, and `sync`
    /// is an explicit request: both run a semantic apply with someone waiting.
    /// Classifying those as background would idle the reserve for nobody while
    /// throttling the very caller it exists for.
    #[test]
    fn work_a_caller_waits_on_is_not_held_to_the_background_share() {
        let pool = WorkerPool::new(24);

        let background = pool.lease_for(24, Work::Background);
        assert_eq!(background.workers(), 24 - pool.reserved_for_interactive());
        drop(background);

        let interactive = pool.lease_for(24, Work::Interactive);
        assert_eq!(
            interactive.workers(),
            24,
            "an apply a caller is waiting on may use the whole pool"
        );
    }

    #[test]
    fn the_reserve_stands_even_when_the_pool_is_otherwise_idle() {
        // Held without preempting a running build, so the guarantee needs no
        // cooperation from the background worker.
        let pool = WorkerPool::new(8);
        let build = pool.lease_background(8);
        assert_eq!(
            build.workers(),
            8 - pool.reserved_for_interactive(),
            "background stops at the reserve even with nothing else running"
        );
    }

    #[test]
    fn interactive_work_may_still_take_the_whole_pool() {
        // The reserve bounds background work only; nothing is idled to hold it.
        let pool = WorkerPool::new(12);
        assert_eq!(pool.lease(12).workers(), 12);
    }

    #[test]
    fn background_always_runs_however_small_the_pool() {
        // On a single-core machine the reserve is the whole pool, so background
        // may take nothing - it must still fall to the floor rather than to
        // zero, or the build would never finish. At every size it also leaves
        // the reserve alone.
        for capacity in 1..=16 {
            let pool = WorkerPool::new(capacity);
            let build = pool.lease_background(64);
            assert!(
                build.workers() >= 1,
                "capacity {capacity} starved the build entirely"
            );
            assert!(
                build.granted <= capacity.saturating_sub(pool.reserved_for_interactive()),
                "capacity {capacity}: background took {} of {capacity}, eating the {} reserved",
                build.granted,
                pool.reserved_for_interactive()
            );
        }
        // The one-core case specifically: the floor, not zero.
        assert_eq!(WorkerPool::new(1).lease_background(64).workers(), 1);
    }

    /// A quarter alone left small hosts exactly where they started.
    ///
    /// A 4-core laptop at the default `high` load has capacity 3. A quarter of
    /// that is one worker, background took the other two, and the query that
    /// arrived during the build got the single-worker floor — the reserve was
    /// reported but bought nothing. Three is the smallest capacity that can
    /// hold both sides, so it is the case worth pinning.
    #[test]
    fn a_query_beats_the_floor_on_a_small_host() {
        for capacity in 3..=16 {
            let pool = WorkerPool::new(capacity);
            let _build = pool.lease_background(64);
            let query = pool.lease(64);
            assert!(
                query.workers() >= 2,
                "capacity {capacity}: a query got {} worker(s) while the build ran",
                query.workers()
            );
        }
    }

    /// Below capacity 3 the reserve cannot be kept, and must not be claimed.
    ///
    /// Two workers do not split three ways: leaving two for a query would push
    /// the build off the pool entirely. Background keeps one, so a query really
    /// does get the floor here — `reserved_for_interactive` has to report that
    /// rather than a guarantee the host cannot keep.
    #[test]
    fn a_host_too_small_to_reserve_says_so() {
        for capacity in 1..=2 {
            let pool = WorkerPool::new(capacity);
            assert_eq!(
                pool.reserved_for_interactive(),
                1,
                "capacity {capacity} must not advertise a reserve it cannot hold"
            );
        }
        // And the reserve never grows past what leaves background a worker.
        for capacity in 1..=64 {
            let pool = WorkerPool::new(capacity);
            assert!(
                pool.reserved_for_interactive() < capacity.max(2),
                "capacity {capacity} reserved {}, leaving the build nothing",
                pool.reserved_for_interactive()
            );
        }
    }

    /// Anything sized from the worker count must use the share, not capacity.
    ///
    /// A batch sized from capacity hands background work more per worker than
    /// it can ever run: on a 4-core host at `high` (capacity 3, reserve 2) the
    /// one background worker got a batch built for three, tripling both the
    /// apply-lock hold and the gap between cancellation checks.
    #[test]
    fn the_background_share_is_what_background_batches_are_sized_from() {
        for capacity in 1..=64 {
            let pool = WorkerPool::new(capacity);
            let share = pool.share_for(Work::Background);
            assert!(share >= 1, "capacity {capacity}: background share of zero");

            let granted = pool.lease_background(64).workers();
            assert!(
                share >= granted,
                "capacity {capacity}: share {share} under-promises the {granted} granted"
            );
            assert!(
                granted >= share,
                "capacity {capacity}: share {share} over-promises the {granted} granted"
            );
        }
        // Interactive work may take the whole pool, so its share is the whole pool.
        assert_eq!(WorkerPool::new(12).share_for(Work::Interactive), 12);
    }

    #[test]
    fn a_lease_never_blocks_and_never_grants_zero() {
        let pool = WorkerPool::new(2);
        let _a = pool.lease(2);
        // Pool is empty; these must still return promptly with a usable count.
        let b = pool.lease(4);
        let c = pool.lease(1);
        assert_eq!(b.workers(), 1);
        assert_eq!(c.workers(), 1);
    }

    #[test]
    fn partial_availability_is_granted_rather_than_refused() {
        let pool = WorkerPool::new(10);
        let _big = pool.lease(7);
        let rest = pool.lease(6);
        assert_eq!(rest.workers(), 3, "takes what is free instead of waiting");
    }

    #[test]
    fn capacity_is_never_zero_however_it_is_configured() {
        assert_eq!(WorkerPool::new(0).capacity(), 1);
        assert_eq!(WorkerPool::new(0).lease(4).workers(), 1);
    }
}
