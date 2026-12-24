//! Shared per-user product state under `~/.glidermcp`: the anonymous install
//! id (one machine-user = one install across all GliderMCP products) and the
//! first-run notice sentinel. Contract: the telemetry service contract.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

/// Gates the first-run notice. Shared with glider and tglider (the telemetry service contract).
const FIRST_RUN_SENTINEL: &str = "telemetry-notice-shown";

/// Gates the notice for the search-route fields. Scout-owned, so bumping it never re-notifies
/// a user about a product whose collection did not change.
const ROUTE_NOTICE_SENTINEL: &str = "telemetry-notice-shown-scout-routes";

pub fn glidermcp_dir() -> Option<PathBuf> {
    dirs::home_dir().map(|h| h.join(".glidermcp"))
}

fn is_guid(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 36 {
        return false;
    }
    s.char_indices().all(|(i, c)| match i {
        8 | 13 | 18 | 23 => c == '-',
        _ => c.is_ascii_hexdigit(),
    })
}

/// Read the shared install id, creating it on first run. Returns
/// `(install_id, first_run)`. Any failure degrades to a session-local id, which telemetry
/// accepts: a lost id costs one run of aggregation.
pub fn read_or_create_install_id(dir: &Path) -> (String, bool) {
    let (id, first_run, _durable) = read_or_create_install_id_detailed(dir);
    (id, first_run)
}

/// The install id, whether this run created it, and whether it is **durable** — actually stored
/// under `~/.glidermcp`, so the next run reports the same one.
///
/// Race-safe across products: the winner writes with `create_new`, the loser re-reads the
/// winner's value (mirroring the tglider client).
///
/// Feedback needs the third flag where telemetry does not. The worker's per-install cap is the
/// spam guard on a public issue tracker, and an id that changes every run defeats it, so feedback
/// disables itself rather than quietly spending somebody else's allowance.
pub fn read_or_create_install_id_detailed(dir: &Path) -> (String, bool, bool) {
    let path = dir.join("install-id");
    if let Ok(text) = fs::read_to_string(&path) {
        let id = text.trim().to_ascii_lowercase();
        if is_guid(&id) {
            return (id, false, true);
        }
    }
    let fresh = uuid::Uuid::new_v4().to_string();
    if fs::create_dir_all(dir).is_err() {
        return (fresh, false, false);
    }
    // A file that exists and holds no id is not a race: `create_new` would report it as one for
    // ever, and feedback, which needs a durable id, would stay disabled after every restart. Take
    // the invalid file out of the way first, so the write below either succeeds or loses a real
    // race to another product.
    //
    // A repair is not a first run. The id is new, but the install is not, and `firstRun` counts
    // installs.
    // An **empty** file is not corruption: `create_new` above makes the file before it writes the
    // id, so another product may be between those two steps right now. Removing it there would
    // leave that process writing to an unlinked file while its id is the one this path holds, and
    // the two would disagree for ever. Repair only a file that holds something that is not an id.
    let repaired =
        fs::read_to_string(&path).is_ok_and(|t| !t.trim().is_empty() && !is_guid(t.trim()));
    if repaired {
        let _ = fs::remove_file(&path);
    }
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
    {
        Ok(mut f) => {
            use std::io::Write as _;
            if f.write_all(fresh.as_bytes()).is_ok() {
                (fresh, !repaired, true)
            } else {
                (fresh, false, false)
            }
        }
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {
            // Lost the race: another product just created it — use theirs.
            match fs::read_to_string(&path) {
                Ok(text) if is_guid(text.trim()) => (text.trim().to_ascii_lowercase(), false, true),
                _ => (fresh, false, false),
            }
        }
        Err(_) => (fresh, false, false),
    }
}

/// Print whichever telemetry notices this install still owes, at most one line.
///
/// A new install sees the first-run notice, which already names the search-route fields, so
/// the route sentinel is claimed without printing — two notices in a row would read as a bug.
/// An install that predates those fields has the shared sentinel already and sees only the
/// route line.
pub fn print_pending_telemetry_notices(dir: &Path) {
    if maybe_print_first_run_notice(dir) {
        let _ = claim_sentinel(dir, ROUTE_NOTICE_SENTINEL);
        return;
    }
    maybe_print_route_telemetry_notice(dir);
}

/// Print the one-time first-run notice to stderr, gated by the shared
/// sentinel. Returns whether the notice was printed now.
pub fn maybe_print_first_run_notice(dir: &Path) -> bool {
    claim_sentinel(dir, FIRST_RUN_SENTINEL)
        .inspect(|_| {
            eprintln!(
                "scout collects anonymous usage telemetry to improve the product. \
             It sends tool names, durations, which search route answered, and error \
             categories. It never sends code, paths, file names, or your queries. \
             Disable with --no-telemetry or DO_NOT_TRACK=1. \
             Details: https://glidermcp.com/privacy"
            );
        })
        .is_some()
}

/// Print a one-time notice that scout now reports the search route, gated by its own
/// sentinel. Returns whether the notice was printed now.
///
/// The first-run sentinel is shared by every GliderMCP product, so an install that already
/// ran any of them never sees the notice above again. Without this, an existing scout
/// install would start sending a category of data its notice never named. This sentinel is
/// scout-owned and additive: the shared one keeps its meaning for the other products.
pub fn maybe_print_route_telemetry_notice(dir: &Path) -> bool {
    claim_sentinel(dir, ROUTE_NOTICE_SENTINEL)
        .inspect(|_| {
            eprintln!(
                "scout now also reports which search route answered a search. \
             It never sends your queries or how many results they found. \
             Disable with --no-telemetry or DO_NOT_TRACK=1. \
             Details: https://glidermcp.com/privacy"
            );
        })
        .is_some()
}

/// Create `dir/name` exactly once. `Some(())` means this call created it, so the caller
/// owns the one-time action. Any failure returns `None` — a notice is never worth a crash,
/// and staying silent beats printing on every start.
fn claim_sentinel(dir: &Path, name: &str) -> Option<()> {
    let sentinel = dir.join(name);
    if sentinel.exists() || fs::create_dir_all(dir).is_err() {
        return None;
    }
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&sentinel)
        .ok()
        .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_then_reuses_install_id() {
        let dir = tempfile::tempdir().unwrap();
        let (id1, first1) = read_or_create_install_id(dir.path());
        assert!(is_guid(&id1));
        assert!(first1, "first call creates");
        let (id2, first2) = read_or_create_install_id(dir.path());
        assert_eq!(id1, id2, "second call reads the same id");
        assert!(!first2);
    }

    /// A file that holds no id is repaired, not worked around. Leaving it in place made every
    /// later run read the same invalid file and fall back to a session-local id, which telemetry
    /// tolerates and feedback cannot: it needs an id the next run will report too.
    #[test]
    fn corrupt_id_is_replaced_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("install-id"), "not-a-guid").unwrap();

        let (id, first, durable) = read_or_create_install_id_detailed(dir.path());
        assert!(is_guid(&id));
        assert!(
            durable,
            "the repaired id must survive the run that wrote it"
        );
        assert!(!first, "a repair is not a new install");

        // The next run reads the repaired file rather than minting another id.
        let (again, first_again, durable_again) = read_or_create_install_id_detailed(dir.path());
        assert_eq!(again, id);
        assert!(!first_again);
        assert!(durable_again);
    }

    /// `create_new` makes the file before it writes the id, so an empty file may be another
    /// product mid-creation. Removing it there would leave that process writing to an unlinked
    /// file while this path holds a different id, and the two would disagree for ever.
    #[test]
    fn an_empty_id_file_is_left_for_its_writer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("install-id");
        std::fs::write(&path, "").unwrap();

        let (id, first, durable) = read_or_create_install_id_detailed(dir.path());
        assert!(is_guid(&id));
        assert!(!first);
        assert!(!durable, "an id this run could not store is not durable");
        assert!(path.exists(), "the other writer's file must survive");
    }

    #[test]
    fn notice_printed_once_then_sentinel_gated() {
        let dir = tempfile::tempdir().unwrap();
        assert!(maybe_print_first_run_notice(dir.path()));
        assert!(
            !maybe_print_first_run_notice(dir.path()),
            "sentinel gates the second run"
        );
        assert!(dir.path().join("telemetry-notice-shown").exists());
    }

    // An install that predates the search-route fields already holds the shared sentinel, so it
    // never sees the first-run notice again. Without a scout-owned sentinel it would start
    // sending a category of data no notice it saw ever named.
    #[test]
    fn existing_install_is_notified_about_the_route_fields() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(FIRST_RUN_SENTINEL), "").unwrap();

        assert!(
            !maybe_print_first_run_notice(dir.path()),
            "already notified once"
        );
        assert!(
            maybe_print_route_telemetry_notice(dir.path()),
            "an install that predates the route fields is told about them"
        );
        assert!(
            !maybe_print_route_telemetry_notice(dir.path()),
            "and only once — the scout sentinel gates the second run"
        );
        assert!(dir.path().join(ROUTE_NOTICE_SENTINEL).exists());
    }

    // A new install hears about the route fields from the first-run notice itself, so it must
    // not get a second line right after the first.
    #[test]
    fn new_install_gets_one_notice_not_two() {
        let dir = tempfile::tempdir().unwrap();
        print_pending_telemetry_notices(dir.path());

        assert!(dir.path().join(FIRST_RUN_SENTINEL).exists());
        assert!(
            dir.path().join(ROUTE_NOTICE_SENTINEL).exists(),
            "the route notice is claimed, not printed, when the first-run notice covered it"
        );
        assert!(
            !maybe_print_route_telemetry_notice(dir.path()),
            "so a later start stays silent"
        );
    }

    // The sentinels are distinct files: bumping scout's must never re-notify a user about
    // glider or tglider, whose collection did not change.
    #[test]
    fn route_sentinel_is_scout_owned_and_distinct() {
        assert_ne!(FIRST_RUN_SENTINEL, ROUTE_NOTICE_SENTINEL);
        assert!(ROUTE_NOTICE_SENTINEL.starts_with(FIRST_RUN_SENTINEL));

        // Claiming the route sentinel leaves the shared one untouched, so a product that has
        // not notified this user yet still does.
        let dir = tempfile::tempdir().unwrap();
        assert!(maybe_print_route_telemetry_notice(dir.path()));
        assert!(!dir.path().join(FIRST_RUN_SENTINEL).exists());
    }

    #[test]
    fn guid_shape_matches_ingest_worker() {
        // Ingest GUID_RE: 8-4-4-4-12 hex.
        let (id, _) = read_or_create_install_id(tempfile::tempdir().unwrap().path());
        let parts: Vec<&str> = id.split('-').collect();
        assert_eq!(
            parts.iter().map(|p| p.len()).collect::<Vec<_>>(),
            vec![8, 4, 4, 4, 12]
        );
    }
}
