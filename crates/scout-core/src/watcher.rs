//! Filesystem watcher: notify events → filter → debounce/batch.
//!
//! Contract (watcher.md, scout variant): 250 ms reset-window debounce — a
//! quiet period must elapse before a batch is due — with the window
//! extension capped at 2 s of continuous events so an edit storm cannot
//! starve the index. Pending paths dedup in a set. The milliseconds are
//! tuning knobs, not invariants; `Batcher` takes them injected so tests are
//! deterministic.

use crate::config::ScoutConfig;
use crate::gate::FreshnessGate;
use crate::ignore_rules::WatcherIgnore;
use notify::event::{AccessKind, AccessMode};
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher as _};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const DEFAULT_DEBOUNCE: Duration = Duration::from_millis(250);
pub const DEFAULT_WINDOW_CAP: Duration = Duration::from_secs(2);

/// Pure debounce/batch state: reset-window with a cap. No timers of its
/// own — callers pass `Instant`s, which is what makes it unit-testable.
#[derive(Debug)]
pub struct Batcher {
    pending: HashSet<String>,
    window_start: Option<Instant>,
    last_event: Option<Instant>,
    debounce: Duration,
    cap: Duration,
}

impl Batcher {
    pub fn new(debounce: Duration, cap: Duration) -> Self {
        Batcher {
            pending: HashSet::new(),
            window_start: None,
            last_event: None,
            debounce,
            cap,
        }
    }

    /// Record a changed workspace-relative path. Each event resets the
    /// quiet-period window; the first event of a batch starts the cap clock.
    pub fn offer(&mut self, workspace_relative: String, now: Instant) {
        if self.pending.is_empty() {
            self.window_start = Some(now);
        }
        self.pending.insert(workspace_relative);
        self.last_event = Some(now);
    }

    /// Whether the batch should flush: a quiet period elapsed, or the batch
    /// has been open for the cap duration despite continuous events.
    pub fn due(&self, now: Instant) -> bool {
        if self.pending.is_empty() {
            return false;
        }
        let quiet = self
            .last_event
            .is_some_and(|t| now.duration_since(t) >= self.debounce);
        let capped = self
            .window_start
            .is_some_and(|t| now.duration_since(t) >= self.cap);
        quiet || capped
    }

    /// Take everything pending and reset the windows. The freshness gate
    /// drains unconditionally (due-ness only matters for background flushes).
    pub fn drain(&mut self) -> Vec<String> {
        self.window_start = None;
        self.last_event = None;
        self.pending.drain().collect()
    }

    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    /// How long the open batch has been waiting, from its first event.
    ///
    /// `pending_count` alone is a point-in-time number, so a frozen backlog
    /// and a busy one look identical. `due` fires at `cap` at the latest, so a
    /// backlog older than `cap` by orders of magnitude means the flusher is
    /// not landing.
    pub fn backlog_age(&self, now: Instant) -> Option<Duration> {
        self.window_start.map(|t| now.saturating_duration_since(t))
    }

    /// The window cap: the age past which an open batch is overdue.
    pub fn window_cap(&self) -> Duration {
        self.cap
    }
}

impl Default for Batcher {
    fn default() -> Self {
        Batcher::new(DEFAULT_DEBOUNCE, DEFAULT_WINDOW_CAP)
    }
}

/// Whether an event says a file was read rather than changed.
///
/// notify's inotify mask includes `IN_OPEN` and `IN_CLOSE_NOWRITE`, so on Linux
/// every file scout opens to scan comes straight back as an event. Without this
/// the effect compounds: a query reads N files, the watcher queues all N, the
/// next query drains and re-applies them, and reading *those* queues them
/// again — a treadmill that never empties on a workspace nobody is editing. It
/// makes the semantic tier re-hash the scanned set after every query, and it
/// invalidates a continuation token before the caller can ever use one.
///
/// `Close(Write)` is deliberately not here: inotify maps `IN_CLOSE_WRITE` under
/// `Access`, and that one *is* how a completed write arrives.
///
/// Windows never showed this — `ReadDirectoryChangesW` has no read
/// notification — so it only ever appeared on Linux CI.
fn is_read_only_access(kind: &EventKind) -> bool {
    matches!(
        kind,
        EventKind::Access(AccessKind::Open(_))
            | EventKind::Access(AccessKind::Read)
            | EventKind::Access(AccessKind::Close(AccessMode::Read))
    )
}

/// The OS-level watcher: forwards notify events into the gate's batcher
/// after workspace filtering. Dropping the handle stops watching.
pub struct WorkspaceWatcher {
    _watcher: RecommendedWatcher,
}

impl WorkspaceWatcher {
    pub fn start(
        root: PathBuf,
        config: &ScoutConfig,
        gate: Arc<FreshnessGate>,
    ) -> notify::Result<Self> {
        let event_root = root.clone();
        // Build the ignore matcher once so gitignored build churn is dropped
        // at the watcher and never triggers a membership re-walk.
        let ignore = WatcherIgnore::build(&root, config);
        let mut watcher =
            notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
                let Ok(event) = event else { return };
                if is_read_only_access(&event.kind) {
                    return;
                }
                let now = Instant::now();
                for path in event.paths {
                    if let Some(rel) = ignore.to_indexable_relative(&event_root, &path) {
                        gate.offer(rel, now);
                    }
                }
            })?;
        watcher.watch(&root, RecursiveMode::Recursive)?;
        Ok(WorkspaceWatcher { _watcher: watcher })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A read is not a change.
    ///
    /// notify's inotify mask carries IN_OPEN and IN_CLOSE_NOWRITE, so on Linux
    /// the files a scan reads come back as events and the index re-applies its
    /// own reads forever. Windows has no read notification, so only Linux CI
    /// ever saw it.
    #[test]
    fn opening_a_file_to_read_it_is_not_a_change() {
        for kind in [
            EventKind::Access(AccessKind::Open(AccessMode::Any)),
            EventKind::Access(AccessKind::Open(AccessMode::Read)),
            EventKind::Access(AccessKind::Read),
            EventKind::Access(AccessKind::Close(AccessMode::Read)),
        ] {
            assert!(is_read_only_access(&kind), "{kind:?} is a read");
        }
    }

    /// Everything that reports an actual change must still get through -
    /// including the close-after-write that inotify files under `Access`.
    #[test]
    fn a_completed_write_is_still_a_change() {
        use notify::event::{CreateKind, DataChange, ModifyKind, RemoveKind, RenameMode};
        for kind in [
            EventKind::Access(AccessKind::Close(AccessMode::Write)),
            EventKind::Modify(ModifyKind::Data(DataChange::Any)),
            EventKind::Modify(ModifyKind::Name(RenameMode::Both)),
            EventKind::Create(CreateKind::File),
            EventKind::Remove(RemoveKind::File),
            EventKind::Any,
        ] {
            assert!(!is_read_only_access(&kind), "{kind:?} is a change");
        }
    }

    const D: Duration = Duration::from_millis(250);
    const CAP: Duration = Duration::from_secs(2);

    #[test]
    fn burst_coalesces_and_dedups() {
        let mut b = Batcher::new(D, CAP);
        let t0 = Instant::now();
        b.offer("a.rs".into(), t0);
        b.offer("b.rs".into(), t0 + Duration::from_millis(50));
        b.offer("a.rs".into(), t0 + Duration::from_millis(100));
        assert_eq!(b.pending_count(), 2, "duplicate paths dedup");
        assert!(!b.due(t0 + Duration::from_millis(100)), "window still open");
        assert!(
            b.due(t0 + Duration::from_millis(100) + D),
            "quiet period elapsed"
        );
        let mut drained = b.drain();
        drained.sort();
        assert_eq!(drained, vec!["a.rs".to_string(), "b.rs".to_string()]);
        assert_eq!(b.pending_count(), 0);
    }

    #[test]
    fn each_event_resets_the_window() {
        let mut b = Batcher::new(D, CAP);
        let t0 = Instant::now();
        b.offer("a.rs".into(), t0);
        // Just before the quiet period elapses, another event arrives.
        let t1 = t0 + Duration::from_millis(200);
        b.offer("b.rs".into(), t1);
        assert!(
            !b.due(t0 + D),
            "first event's window was reset by the second"
        );
        assert!(b.due(t1 + D));
    }

    #[test]
    fn continuous_events_flush_at_the_cap() {
        let mut b = Batcher::new(D, CAP);
        let t0 = Instant::now();
        // An event every 100ms forever: the reset-window alone would never
        // flush; the cap forces it at 2s.
        let mut t = t0;
        while t < t0 + CAP {
            b.offer(format!("f{}.rs", t.duration_since(t0).as_millis()), t);
            t += Duration::from_millis(100);
        }
        assert!(
            b.due(t0 + CAP),
            "cap bounds the window despite continuous events"
        );
    }

    #[test]
    fn empty_batcher_is_never_due() {
        let mut b = Batcher::new(D, CAP);
        assert!(!b.due(Instant::now()));
        b.offer("a.rs".into(), Instant::now());
        b.drain();
        assert!(
            !b.due(Instant::now() + CAP + D),
            "drain resets windows; no empty flush"
        );
    }
}
