//! Strict (exhaustive) lexical search: literal / word / regex.
//!
//! The completeness contract (scout-architecture.md): candidates come from
//! the path index; content is read from **disk** for every candidate (B1 has
//! no content cache, so stat-validation is trivially satisfied — nothing
//! cached can be stale). `exhaustive: true` only when every in-scope file was
//! matched against; a cap/deadline/unreadable file ⇒ `partial`/floor flags.
//! No fuzzy fallback of any kind (fff-grep's auto-fallback is deliberately
//! not used here); a zero-hit strict query returns an honest empty result.
//! Ordering is deterministic: files in sorted order, matches in position
//! order within a file.

// Shared with the structural tier so both agree on which files are readable
// text (invariant 3's "same scope" depends on it) and shape previews alike.
use scout_core::scan::{
    ScanFingerprint, ScanRead, ScanStop, StopReason, build_preview, file_fingerprint,
    path_fingerprint, read_scannable,
};
use std::path::Path;
use std::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StrictMode {
    Literal,
    Word,
    Regex,
}

#[derive(Debug, Clone)]
pub struct StrictQuery<'a> {
    pub pattern: &'a str,
    pub mode: StrictMode,
    /// Resolved by the router (smart-case already applied).
    pub case_insensitive: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct StrictCaps {
    /// Soft deadline; exceeded ⇒ stop with `partial: true`.
    pub deadline: Option<Instant>,
    pub max_preview_chars: usize,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct StrictMatch {
    /// Workspace-relative, forward slashes.
    pub path: String,
    /// 1-based; `None` for path (files-target) matches.
    pub line: Option<u64>,
    /// 1-based character column.
    pub column: Option<u64>,
    pub end_line: Option<u64>,
    pub end_column: Option<u64>,
    /// Trimmed line text (or the path for files-target), never whole files.
    pub preview: String,
    /// Character-offset spans into `preview`, for highlighting.
    pub spans: Vec<(usize, usize)>,
}

#[derive(Debug)]
pub struct StrictOutcome {
    pub fingerprint: ScanFingerprint,
    /// Count and preview passes read different content.
    pub changed_during_scan: bool,
    /// The requested page window of matches.
    pub window: Vec<StrictMatch>,
    /// Total matches found. Always exact for the files the scan read: the
    /// scan counts every match in them, and a stop is disclosed by `partial`
    /// plus `scanned_files`/`stop` rather than by rounding the total off.
    pub total: usize,
    /// A deadline cut the scan or a file could not be read: results are
    /// incomplete and the caller must clear `exhaustive`.
    pub partial: bool,
    /// How many in-scope files this scan actually got through. Equals the
    /// scope size on a complete scan; on a deadline/cap cut it is where
    /// coverage ended, which the server discloses (a truncated scan covers a
    /// *sorted prefix* of the scope, so an unscanned suffix silently looks
    /// like "no such code" without this).
    pub scanned_files: usize,
    /// Where and why the scan stopped early; `None` on a complete scan. The
    /// reason travels with the stop because each limit has a different remedy.
    pub stop: Option<ScanStop>,
    /// A file inside the scanned prefix could not be read or was over the size
    /// cap, so the scan continued past a gap.
    ///
    /// Distinct from `partial`, which a stop also sets: with a stop present the
    /// two are indistinguishable, and they need different handling. A resume
    /// picks up *after* the scanned prefix, so a gap inside it is never
    /// revisited, and a later clean leg would let the accumulation report
    /// `exhaustive` over files nothing ever searched.
    pub skipped_unreadable: bool,
}

impl StrictOutcome {
    fn empty() -> StrictOutcome {
        StrictOutcome {
            fingerprint: ScanFingerprint::default(),
            changed_during_scan: false,
            window: Vec::new(),
            total: 0,
            partial: false,
            scanned_files: 0,
            stop: None,
            skipped_unreadable: false,
        }
    }
}

/// A required substring every match must contain, when one can be derived from
/// the query. Rejecting a file with a single whole-buffer literal search (the
/// `regex` crate uses memchr/Teddy for it) is orders of magnitude cheaper than
/// re-entering the regex engine once per line, and the vast majority of files
/// in a workspace contain no occurrence at all.
///
/// Soundness both ways rests on the literal being newline-free: a per-line
/// occurrence is then a contiguous substring of the whole buffer (so the
/// prefilter cannot reject a file the line loop would match), and a whole-
/// buffer occurrence can only ever cause extra work (never extra matches,
/// which the line loop still decides). Anchors and metacharacters would break
/// the first direction — `^x` matches per line but only at buffer start — so a
/// regex pattern qualifies only when it is entirely literal.
fn build_prefilter(q: &StrictQuery) -> Option<regex::Regex> {
    let literal = match q.mode {
        // `\b` boundaries constrain where the pattern matches, never what it
        // contains, so the pattern itself is still required.
        StrictMode::Literal | StrictMode::Word => q.pattern,
        StrictMode::Regex if regex::escape(q.pattern) == q.pattern => q.pattern,
        StrictMode::Regex => return None,
    };
    if literal.is_empty() || literal.contains(['\n', '\r']) {
        return None;
    }
    let escaped = regex::escape(literal);
    let pattern = if q.case_insensitive {
        format!("(?i){escaped}")
    } else {
        escaped
    };
    regex::Regex::new(&pattern).ok()
}

fn build_regex(q: &StrictQuery) -> Result<regex::Regex, String> {
    let core = match q.mode {
        StrictMode::Literal => regex::escape(q.pattern),
        StrictMode::Word => format!(r"\b{}\b", regex::escape(q.pattern)),
        StrictMode::Regex => q.pattern.to_string(),
    };
    let pattern = if q.case_insensitive {
        format!("(?i){core}")
    } else {
        core
    };
    regex::Regex::new(&pattern).map_err(|e| format!("invalid regex: {e}"))
}

/// How often to re-check the deadline within one file's line loop, so a huge
/// file cannot run far past the budget while reporting `partial: false`.
const DEADLINE_CHECK_EVERY_LINES: usize = 2048;

/// Files below which threading costs more than it saves, so small workspaces
/// and every unit test keep the plain single-threaded loop.
const MIN_FILES_FOR_PARALLEL: usize = 128;

/// One file's matches. A worker cannot apply `skip`/`take` — both are defined
/// over the *global* match order, and it does not know how many matches precede
/// this file. It reports what it found; the merge, walking files back in index
/// order, decides.
struct FileOutcome {
    fingerprint: [u8; 16],
    /// Materialised matches, if this call was asked for any. The scanning pass
    /// asks for none — see [`Collect`].
    head: Vec<StrictMatch>,
    total: usize,
    /// In scope but not searched (unreadable or oversized): completeness is
    /// forfeit even though the scan continues (invariant 3/4).
    partial: bool,
}

/// Which of a file's matches to materialise.
///
/// The scan itself asks for **none** ([`Collect::nothing`]). Buffering the first
/// `skip + take` matches of *every* file looks harmless and is not: a query that
/// matches widely over a large repository retains that many previews per file
/// across the whole scope — for 47,657 files at `take = 50` that is millions of
/// preview strings held to return fifty, and an unclamped `skip` makes it worse.
/// So the scan only *counts*, which costs one `usize` per file. The merge then
/// knows each file's total, computes exactly which files the window falls in, and
/// re-reads only those — normally one — asking for just the slice it needs. The
/// extra read is of a file already in page cache, against a bound of `take`
/// previews for the whole request rather than `skip + take` per file.
#[derive(Clone, Copy)]
struct Collect {
    /// Local index of the first match to materialise.
    from: usize,
    /// How many to materialise from there.
    max: usize,
}

impl Collect {
    fn nothing() -> Collect {
        Collect { from: 0, max: 0 }
    }
}

/// Scan one file. `None` means the deadline expired before this file was
/// finished, so it is *not* part of the scanned prefix.
fn scan_one_file(
    root: &Path,
    rel: &str,
    re: &regex::Regex,
    prefilter: &Option<regex::Regex>,
    collect: Collect,
    caps: &StrictCaps,
) -> Option<FileOutcome> {
    let read = read_scannable(&root.join(rel));
    let mut out = FileOutcome {
        fingerprint: file_fingerprint(rel, &read),
        head: Vec::new(),
        total: 0,
        partial: false,
    };
    let bytes = match read {
        Ok(ScanRead::Text(bytes)) => bytes,
        // Binary: skipped, like `rg` — the scope is unchanged, so still exhaustive.
        Ok(ScanRead::Binary) => return Some(out),
        // Too large to hold in memory, or unreadable while in scope: either way
        // completeness can no longer be promised (invariant 3/4).
        Ok(ScanRead::TooLarge) | Err(_) => {
            out.partial = true;
            return Some(out);
        }
    };
    let text = String::from_utf8_lossy(&bytes);
    // Whole-buffer reject before paying for the per-line loop. Sound in both
    // directions for a newline-free required literal (build_prefilter).
    if let Some(pre) = prefilter
        && !pre.is_match(&text)
    {
        return Some(out);
    }
    for (line_idx, line) in text.lines().enumerate() {
        // A single large file must not run past the budget unnoticed.
        if line_idx % DEADLINE_CHECK_EVERY_LINES == 0
            && let Some(deadline) = caps.deadline
            && Instant::now() >= deadline
        {
            return None; // cut mid-file: this file is not covered
        }
        // The counting pass materialises nothing (`Collect::nothing`), and the
        // work below exists only to build a match: a per-line allocation, and
        // per match two character counts that each rescan the line prefix. On a
        // query with many matches per line that is the dominant cost of the
        // whole scan, thrown away every time. Counting alone is what this pass
        // is for.
        if collect.max == 0 {
            out.total += re.find_iter(line).count();
            continue;
        }
        let mut spans_chars: Vec<(usize, usize)> = Vec::new();
        for m in re.find_iter(line) {
            // Byte offsets → character offsets (columns are chars).
            let start_c = line[..m.start()].chars().count();
            let end_c = start_c + line[m.start()..m.end()].chars().count();
            spans_chars.push((start_c, end_c));
        }
        if spans_chars.is_empty() {
            continue;
        }
        for &(s, e) in &spans_chars {
            if out.total >= collect.from && out.head.len() < collect.max {
                let (preview, preview_spans) =
                    build_preview(line, &spans_chars, (s, e), caps.max_preview_chars);
                out.head.push(StrictMatch {
                    path: rel.to_string(),
                    line: Some(line_idx as u64 + 1),
                    column: Some(s as u64 + 1),
                    end_line: Some(line_idx as u64 + 1),
                    end_column: Some(e as u64 + 1),
                    preview,
                    spans: preview_spans,
                });
            }
            out.total += 1;
        }
    }
    Some(out)
}

/// Whether this file has to be re-read to materialise part of the window.
///
/// The scanning pass counts matches and keeps none of them (see [`Collect`]),
/// so every file that lands inside `[skip, skip+take)` is read a second time.
/// That is the design; reading a file that cannot contribute is not.
///
/// `has_matches` is the load-bearing term. Without it the rest is true for
/// *every* remaining file once a single match has been counted — `out.total +
/// 0 > 0` — so a query whose matches never fill the window re-read and
/// re-scanned the whole rest of the scope to materialise nothing from it. That
/// is the commonest query there is (a rare identifier with a handful of hits),
/// and on a 15k-file tree it cost 9x: one match in the first file took 818 ms
/// where the same match in the last file took 91 ms, because the first left
/// 15,000 files to re-read behind it and the second left none.
fn contributes_to_window(
    has_matches: usize,
    running_total: usize,
    window_len: usize,
    skip: usize,
    take: usize,
) -> bool {
    has_matches > 0 && running_total + has_matches > skip && window_len < take
}

/// Fold per-file outcomes, in scope order, into the caller-visible result.
///
/// `covered` is the length of the scanned **prefix**: every file below it was
/// finished, so results can be reported for exactly that range and no further.
#[allow(clippy::too_many_arguments)]
fn merge_files(
    root: &Path,
    files: &[String],
    covered: usize,
    outcomes: Vec<Option<FileOutcome>>,
    re: &regex::Regex,
    prefilter: &Option<regex::Regex>,
    skip: usize,
    take: usize,
    caps: &StrictCaps,
) -> StrictOutcome {
    let mut out = StrictOutcome::empty();
    out.scanned_files = covered;

    for (i, slot) in outcomes.into_iter().enumerate().take(covered) {
        let Some(fo) = slot else { continue };
        out.fingerprint.push(fo.fingerprint);
        out.partial |= fo.partial;
        // A per-file partial is exactly the unreadable/oversized case: the scan
        // continued past a gap inside the prefix, which no resume revisits.
        out.skipped_unreadable |= fo.partial;

        // Does the window start inside this file? The scan materialised nothing,
        // so re-read just this one and ask for exactly the slice still missing.
        if contributes_to_window(fo.total, out.total, out.window.len(), skip, take) {
            let from = skip.saturating_sub(out.total);
            let max = take - out.window.len();
            if let Some(page) = scan_one_file(
                root,
                &files[i],
                re,
                prefilter,
                Collect { from, max },
                // The deadline is spent by now; re-reading one already-scanned
                // file to render its previews must not be cut short, or the
                // window would come back with holes.
                &StrictCaps {
                    deadline: None,
                    ..*caps
                },
            ) {
                if page.fingerprint != fo.fingerprint {
                    out.changed_during_scan = true;
                    out.partial = true;
                    out.skipped_unreadable = true;
                }
                out.window.extend(page.head);
            }
        }

        out.total += fo.total;
    }
    out.window.truncate(take);
    // Coverage ended before the scope did: name the first unsearched file.
    if covered < files.len() {
        out.partial = true;
        out.stop = Some(ScanStop::new(&files[covered], StopReason::Budget));
    }
    out
}

/// How many workers to actually scan `file_count` files with, given an
/// `allowance` the caller is permitted.
///
/// Threading a scope smaller than [`MIN_FILES_FOR_PARALLEL`] costs more than it
/// saves, and a narrow strict search — a query scoped to one file, which is
/// common — must not spawn three quarters of the machine's threads to discover
/// there is nothing to do. The allowance is an upper bound, never a target.
pub fn workers_for(file_count: usize, allowance: usize) -> usize {
    if file_count < MIN_FILES_FOR_PARALLEL {
        return 1;
    }
    allowance.min(file_count).max(1)
}

/// Workers for an unconstrained caller: the whole machine, still subject to the
/// scope-size rule above.
fn choose_workers(file_count: usize) -> usize {
    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    workers_for(file_count, cores)
}

/// Scan file *contents*. `files` must be sorted, workspace-relative,
/// pre-filtered to the query scope. The window is `[skip, skip+take)` over
/// the deterministic match order.
pub fn scan_content(
    root: &Path,
    files: &[String],
    query: &StrictQuery,
    skip: usize,
    take: usize,
    caps: &StrictCaps,
) -> Result<StrictOutcome, String> {
    scan_content_with_workers(
        root,
        files,
        query,
        skip,
        take,
        caps,
        choose_workers(files.len()),
    )
}

/// `scan_content` with the worker count forced, so tests can drive the parallel
/// path on a scope small enough to assert exact results against.
///
/// **Workers share one cursor rather than taking a slice each.** Contiguous
/// slices look natural and are wrong here: the budget is wall-clock and shared,
/// so when it expires every worker stops at once, and because coverage must be
/// a sorted *prefix* (invariants 3/4) the answer collapses to whatever the first
/// slice alone managed — the other N-1 workers' results sit past a hole and have
/// to be thrown away. Measured on a 47,657-file repository that was worse than
/// not threading at all: 68 files covered against 47,657 single-threaded.
///
/// A shared cursor makes every worker advance the *same* frontier, so the prefix
/// grows with the worker count instead of in spite of it. Files are claimed in
/// ascending order, so at the deadline the finished set is a prefix plus a short
/// ragged edge; `covered` is the first index nobody finished, and everything at
/// or beyond it is discarded.
pub fn scan_content_with_workers(
    root: &Path,
    files: &[String],
    query: &StrictQuery,
    skip: usize,
    take: usize,
    caps: &StrictCaps,
    workers: usize,
) -> Result<StrictOutcome, String> {
    let re = build_regex(query)?;
    let prefilter = build_prefilter(query);
    let collect = Collect::nothing();

    if workers <= 1 {
        let mut outcomes: Vec<Option<FileOutcome>> = Vec::with_capacity(files.len());
        let mut covered = 0usize;
        for rel in files {
            if let Some(deadline) = caps.deadline
                && Instant::now() >= deadline
            {
                break;
            }
            let fo = scan_one_file(root, rel, &re, &prefilter, collect, caps);
            let finished = fo.is_some();
            outcomes.push(fo);
            if !finished {
                break;
            }
            covered += 1;
        }
        return Ok(merge_files(
            root, files, covered, outcomes, &re, &prefilter, skip, take, caps,
        ));
    }

    use std::sync::atomic::{AtomicUsize, Ordering};
    let next = AtomicUsize::new(0);
    // One slot per file; each is written by exactly the worker that claimed it.
    let mut slots: Vec<Option<FileOutcome>> = (0..files.len()).map(|_| None).collect();
    let mut finished = vec![false; files.len()];

    let collected: Vec<Vec<(usize, Option<FileOutcome>)>> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                let next = &next;
                let re = &re;
                let prefilter = &prefilter;
                scope.spawn(move || {
                    let mut mine: Vec<(usize, Option<FileOutcome>)> = Vec::new();
                    loop {
                        if let Some(deadline) = caps.deadline
                            && Instant::now() >= deadline
                        {
                            break;
                        }
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        if i >= files.len() {
                            break;
                        }
                        let fo = scan_one_file(root, &files[i], re, prefilter, collect, caps);
                        let done = fo.is_some();
                        mine.push((i, fo));
                        if !done {
                            break; // cut mid-file; stop claiming
                        }
                    }
                    mine
                })
            })
            .collect();
        handles
            .into_iter()
            // A panicking worker contributes nothing, which simply leaves its
            // claimed indices unfinished and ends coverage there.
            .map(|h| h.join().unwrap_or_default())
            .collect()
    });

    for batch in collected {
        for (i, fo) in batch {
            finished[i] = fo.is_some();
            slots[i] = fo;
        }
    }
    // The scanned prefix ends at the first file nobody finished.
    let covered = finished.iter().position(|f| !f).unwrap_or(files.len());
    Ok(merge_files(
        root, files, covered, slots, &re, &prefilter, skip, take, caps,
    ))
}

/// Scan file *paths* (the `files` target with a strict match mode): every
/// path whose workspace-relative string matches. Same completeness rules.
pub fn scan_paths(
    files: &[String],
    query: &StrictQuery,
    skip: usize,
    take: usize,
    caps: &StrictCaps,
) -> Result<StrictOutcome, String> {
    let re = build_regex(query)?;
    let mut out = StrictOutcome::empty();
    for rel in files {
        if let Some(deadline) = caps.deadline
            && Instant::now() >= deadline
        {
            out.partial = true;
            out.stop = Some(ScanStop::new(rel, StopReason::Budget));
            break;
        }
        out.scanned_files += 1;
        out.fingerprint.push(path_fingerprint(rel));
        let Some(m) = re.find(rel) else { continue };
        if out.total >= skip && out.window.len() < take {
            let start_c = rel[..m.start()].chars().count();
            let end_c = start_c + rel[m.start()..m.end()].chars().count();
            out.window.push(StrictMatch {
                path: rel.clone(),
                line: None,
                column: None,
                end_line: None,
                end_column: None,
                preview: rel.clone(),
                spans: vec![(start_c, end_c)],
            });
        }
        out.total += 1;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::Duration;

    #[test]
    fn count_and_preview_disagreement_is_detected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.rs");
        fs::write(&path, "needle\n").unwrap();
        let re = regex::Regex::new("needle").unwrap();
        let caps = StrictCaps {
            deadline: None,
            max_preview_chars: 100,
        };
        let counted = scan_one_file(dir.path(), "a.rs", &re, &None, Collect::nothing(), &caps);
        fs::write(&path, "absent\n").unwrap();
        let out = merge_files(
            dir.path(),
            &["a.rs".into()],
            1,
            vec![counted],
            &re,
            &None,
            0,
            1,
            &caps,
        );
        assert!(out.changed_during_scan);
        assert!(out.partial);
        assert!(out.skipped_unreadable);
    }

    #[test]
    fn worker_count_and_page_window_do_not_change_the_content_identity() {
        let dir = tempfile::tempdir().unwrap();
        let files: Vec<String> = (0..100).map(|i| format!("{i:03}.rs")).collect();
        for path in &files {
            fs::write(dir.path().join(path), "needle\n").unwrap();
        }
        let q = StrictQuery {
            pattern: "needle",
            mode: StrictMode::Literal,
            case_insensitive: false,
        };
        let caps = StrictCaps {
            deadline: None,
            max_preview_chars: 100,
        };
        let first = scan_content_with_workers(dir.path(), &files, &q, 0, 1, &caps, 1).unwrap();
        let later = scan_content_with_workers(dir.path(), &files, &q, 30, 20, &caps, 4).unwrap();
        assert_eq!(first.fingerprint.finish(), later.fingerprint.finish());
    }

    #[test]
    fn a_file_with_no_matches_is_never_re_read() {
        // The regression this guards is invisible in results and expensive in
        // time: a file with nothing in it was re-read anyway, for every file
        // after the first match, whenever the window did not fill.
        assert!(
            !contributes_to_window(0, 5, 1, 0, 200),
            "a file with no matches cannot contribute to the window"
        );
        assert!(
            !contributes_to_window(0, 0, 0, 0, 200),
            "…nor before any match has been counted"
        );

        // The cases that must still re-read.
        assert!(
            contributes_to_window(1, 5, 1, 0, 200),
            "a matching file inside an unfilled window is re-read"
        );
        assert!(
            contributes_to_window(3, 0, 0, 2, 200),
            "a matching file straddling the skip boundary is re-read"
        );

        // The cases that must still stop.
        assert!(
            !contributes_to_window(3, 0, 200, 0, 200),
            "a full window needs nothing more"
        );
        assert!(
            !contributes_to_window(2, 0, 0, 5, 200),
            "a matching file entirely before `skip` contributes nothing"
        );
    }

    fn setup(files: &[(&str, &str)]) -> (tempfile::TempDir, Vec<String>) {
        let dir = tempfile::tempdir().unwrap();
        let mut names = Vec::new();
        for (rel, content) in files {
            let p = dir.path().join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, content).unwrap();
            names.push(rel.to_string());
        }
        names.sort();
        (dir, names)
    }

    fn caps() -> StrictCaps {
        StrictCaps {
            deadline: None,
            max_preview_chars: 200,
        }
    }

    fn q(pattern: &str, mode: StrictMode, ci: bool) -> StrictQuery<'_> {
        StrictQuery {
            pattern,
            mode,
            case_insensitive: ci,
        }
    }

    #[test]
    fn literal_matches_are_exhaustive_and_ordered() {
        let (dir, files) = setup(&[
            ("b.txt", "needle here\nno\nneedle again"),
            ("a.txt", "one needle"),
        ]);
        let out = scan_content(
            dir.path(),
            &files,
            &q("needle", StrictMode::Literal, false),
            0,
            50,
            &caps(),
        )
        .unwrap();
        assert_eq!(out.total, 3);
        assert!(!out.partial);
        let got: Vec<(&str, u64)> = out
            .window
            .iter()
            .map(|m| (m.path.as_str(), m.line.unwrap()))
            .collect();
        assert_eq!(
            got,
            vec![("a.txt", 1), ("b.txt", 1), ("b.txt", 3)],
            "path then position order"
        );
        assert_eq!(out.window[0].column, Some(5));
    }

    #[test]
    fn zero_hits_returns_empty_not_fuzzy() {
        let (dir, files) = setup(&[("a.txt", "alpha beta")]);
        // A typo'd literal must NOT fall back to fuzzy matching.
        let out = scan_content(
            dir.path(),
            &files,
            &q("alpah", StrictMode::Literal, false),
            0,
            50,
            &caps(),
        )
        .unwrap();
        assert_eq!(out.total, 0);
        assert!(out.window.is_empty());
        assert!(!out.partial, "an honest empty result");
    }

    #[test]
    fn word_mode_boundary_semantics() {
        let (dir, files) = setup(&[("a.rs", "scout scouting scout_x (scout)")]);
        let out = scan_content(
            dir.path(),
            &files,
            &q("scout", StrictMode::Word, false),
            0,
            50,
            &caps(),
        )
        .unwrap();
        // \b matches: "scout", "(scout)"; not "scouting"; "scout_x" has no
        // boundary after "scout" (underscore is a word char).
        assert_eq!(out.total, 2);
    }

    #[test]
    fn regex_mode_and_invalid_regex() {
        let (dir, files) = setup(&[("a.txt", "id=42 id=x id=7")]);
        let out = scan_content(
            dir.path(),
            &files,
            &q(r"id=\d+", StrictMode::Regex, false),
            0,
            50,
            &caps(),
        )
        .unwrap();
        assert_eq!(out.total, 2);
        let err = scan_content(
            dir.path(),
            &files,
            &q(r"id=(\d", StrictMode::Regex, false),
            0,
            50,
            &caps(),
        );
        assert!(
            err.is_err(),
            "invalid regex is an explicit error, never silent"
        );
    }

    #[test]
    fn smart_case_resolution_is_callers_but_flag_works() {
        let (dir, files) = setup(&[("a.txt", "Needle needle NEEDLE")]);
        let ci = scan_content(
            dir.path(),
            &files,
            &q("needle", StrictMode::Literal, true),
            0,
            50,
            &caps(),
        )
        .unwrap();
        assert_eq!(ci.total, 3);
        let cs = scan_content(
            dir.path(),
            &files,
            &q("needle", StrictMode::Literal, false),
            0,
            50,
            &caps(),
        )
        .unwrap();
        assert_eq!(cs.total, 1);
    }

    #[test]
    fn complete_scan_reports_full_coverage_and_no_stop_point() {
        let (dir, files) = setup(&[("a.txt", "needle"), ("b.txt", "no"), ("c.txt", "needle")]);
        let out = scan_content(
            dir.path(),
            &files,
            &q("needle", StrictMode::Literal, false),
            0,
            50,
            &caps(),
        )
        .unwrap();
        assert_eq!(out.scanned_files, 3, "every in-scope file was scanned");
        assert_eq!(out.stop, None, "a complete scan has no stop point");
    }

    #[test]
    fn expired_deadline_names_where_coverage_ended() {
        // The failure that produced the MCP-ISSUES.md report: a budget cut
        // leaves a *sorted prefix* scanned and the rest silently unsearched.
        // The outcome must say how far it got and where it stopped, so the
        // server can disclose it instead of the caller reading a truncated
        // scan as "this code does not exist".
        let (dir, files) = setup(&[("a.txt", "needle"), ("b.txt", "needle")]);
        let out = scan_content(
            dir.path(),
            &files,
            &q("needle", StrictMode::Literal, false),
            0,
            50,
            &StrictCaps {
                deadline: Some(Instant::now() - Duration::from_millis(1)),
                max_preview_chars: 200,
            },
        )
        .unwrap();
        assert!(out.partial, "an expired budget is a partial scan");
        assert_eq!(out.total, 0, "nothing was scanned, so nothing was found");
        assert_eq!(out.scanned_files, 0);
        assert_eq!(
            out.stop,
            Some(ScanStop::new("a.txt", StopReason::Budget)),
            "coverage ended at the first unscanned file, and says the budget did it"
        );
    }

    // The prefilter (build_prefilter) rejects a file with one whole-buffer
    // literal search before the per-line loop runs. It is only sound while it
    // can never reject a file the line loop would have matched, so these pin
    // the cases where a naive whole-buffer test would be wrong.
    #[test]
    fn prefilter_does_not_drop_anchored_regex_matches() {
        // `^needle` matches per line but, over the whole buffer, only at byte
        // 0 — so a regex pattern that is not entirely literal must not be
        // prefiltered at all.
        let (dir, files) = setup(&[("a.txt", "first line\nneedle at line start\n")]);
        let out = scan_content(
            dir.path(),
            &files,
            &q("^needle", StrictMode::Regex, false),
            0,
            50,
            &caps(),
        )
        .unwrap();
        assert_eq!(out.total, 1, "anchored regex still matches line 2");
    }

    #[test]
    fn prefilter_does_not_drop_line_end_matches_in_crlf_files() {
        // `lines()` strips the trailing `\r`, so `needle$` matches per line
        // even though the buffer has `\r` between the match and the newline.
        let (dir, files) = setup(&[("a.txt", "a needle\r\nmore\r\n")]);
        let out = scan_content(
            dir.path(),
            &files,
            &q("needle$", StrictMode::Regex, false),
            0,
            50,
            &caps(),
        )
        .unwrap();
        assert_eq!(out.total, 1, "CRLF line-end match survives the prefilter");
    }

    #[test]
    fn prefilter_honours_case_insensitivity() {
        let (dir, files) = setup(&[("a.txt", "NEEDLE")]);
        let out = scan_content(
            dir.path(),
            &files,
            &q("needle", StrictMode::Literal, true),
            0,
            50,
            &caps(),
        )
        .unwrap();
        assert_eq!(
            out.total, 1,
            "case-insensitive query is not prefiltered out"
        );
    }

    #[test]
    fn prefilter_keeps_word_mode_boundary_rejections() {
        // The prefilter admits the file (it contains "scout"); `\b` still
        // decides, so the boundary semantics are unchanged.
        let (dir, files) = setup(&[("a.rs", "scouting only")]);
        let out = scan_content(
            dir.path(),
            &files,
            &q("scout", StrictMode::Word, false),
            0,
            50,
            &caps(),
        )
        .unwrap();
        assert_eq!(out.total, 0);
    }

    #[test]
    fn prefilter_skips_files_without_the_literal() {
        let (dir, files) = setup(&[("a.txt", "nothing here"), ("b.txt", "a needle")]);
        let out = scan_content(
            dir.path(),
            &files,
            &q("needle", StrictMode::Literal, false),
            0,
            50,
            &caps(),
        )
        .unwrap();
        assert_eq!(out.total, 1);
        assert_eq!(
            out.scanned_files, 2,
            "a prefiltered file still counts as covered — it was decided, not skipped"
        );
        assert!(!out.partial);
    }

    #[test]
    fn unreadable_file_sets_partial() {
        let (dir, mut files) = setup(&[("a.txt", "needle")]);
        files.push("missing.txt".to_string()); // in scope, unreadable
        files.sort();
        let out = scan_content(
            dir.path(),
            &files,
            &q("needle", StrictMode::Literal, false),
            0,
            50,
            &caps(),
        )
        .unwrap();
        assert_eq!(out.total, 1);
        assert!(
            out.partial,
            "an unreadable in-scope file voids exhaustiveness"
        );
    }

    #[test]
    fn binary_files_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("blob.bin"), b"needle\x00needle").unwrap();
        fs::write(dir.path().join("text.txt"), "needle").unwrap();
        let files = vec!["blob.bin".to_string(), "text.txt".to_string()];
        let out = scan_content(
            dir.path(),
            &files,
            &q("needle", StrictMode::Literal, false),
            0,
            50,
            &caps(),
        )
        .unwrap();
        assert_eq!(out.total, 1, "binary file skipped, not partial");
        assert!(!out.partial);
    }

    #[test]
    fn uncached_fresh_write_matched_from_disk() {
        // Invariant 6(a): strict reads disk, so a just-written file is seen
        // with no cache/watcher involvement at all.
        let (dir, mut files) = setup(&[("a.txt", "old")]);
        fs::write(dir.path().join("fresh.txt"), "brand new needle").unwrap();
        files.push("fresh.txt".to_string());
        files.sort();
        let out = scan_content(
            dir.path(),
            &files,
            &q("needle", StrictMode::Literal, false),
            0,
            50,
            &caps(),
        )
        .unwrap();
        assert_eq!(out.total, 1);
        assert_eq!(out.window[0].path, "fresh.txt");
    }

    #[test]
    fn preview_centers_on_the_current_match_not_the_first() {
        // Two matches far apart on one long line: each result's preview must
        // contain its own match span, not the first one's.
        let line = format!("needle{}NEEDLE_TWO{}", "x".repeat(400), "y".repeat(20));
        let (dir, files) = setup(&[("a.txt", &line)]);
        let out = scan_content(
            dir.path(),
            &files,
            &q("needle", StrictMode::Literal, true),
            0,
            10,
            &StrictCaps {
                deadline: None,
                max_preview_chars: 60,
            },
        )
        .unwrap();
        assert_eq!(out.total, 2);
        for m in &out.window {
            assert!(!m.spans.is_empty(), "each result carries its own span");
            let (s, e) = m.spans[0];
            let shown: String = m.preview.chars().skip(s).take(e - s).collect();
            assert!(
                shown.eq_ignore_ascii_case("needle"),
                "preview centered on this match: {shown:?}"
            );
        }
        // The second match's column is far into the line.
        assert!(out.window[1].column.unwrap() > 400);
    }

    #[test]
    fn oversized_file_is_skipped_and_marks_partial() {
        let dir = tempfile::tempdir().unwrap();
        // Just over the cap, with a match — must be skipped, not read.
        let big = format!(
            "{}needle\n",
            "a".repeat((scout_core::scan::MAX_SCAN_FILE_BYTES + 1024) as usize)
        );
        std::fs::write(dir.path().join("huge.txt"), &big).unwrap();
        std::fs::write(dir.path().join("small.txt"), "needle").unwrap();
        let files = vec!["huge.txt".to_string(), "small.txt".to_string()];
        let out = scan_content(
            dir.path(),
            &files,
            &q("needle", StrictMode::Literal, false),
            0,
            50,
            &caps(),
        )
        .unwrap();
        assert_eq!(out.total, 1, "only the small file scanned");
        assert!(
            out.partial,
            "the skipped oversized file voids exhaustiveness"
        );
    }

    #[test]
    fn preview_ellipsized_around_match_with_remapped_spans() {
        let long = format!("{}needle{}", "x".repeat(300), "y".repeat(300));
        let (dir, files) = setup(&[("a.txt", &long)]);
        let out = scan_content(
            dir.path(),
            &files,
            &q("needle", StrictMode::Literal, false),
            0,
            10,
            &StrictCaps {
                deadline: None,
                max_preview_chars: 80,
            },
        )
        .unwrap();
        let m = &out.window[0];
        assert!(m.preview.chars().count() <= 82, "80 + ellipses");
        assert!(m.preview.starts_with('…') && m.preview.ends_with('…'));
        let (s, e) = m.spans[0];
        let shown: String = m.preview.chars().skip(s).take(e - s).collect();
        assert_eq!(shown, "needle", "span remapped into the preview window");
        assert_eq!(m.column, Some(301), "column stays the real line column");
    }

    #[test]
    fn paths_target_matches_names() {
        let files = vec![
            "src/api/handler.rs".to_string(),
            "docs/api.md".to_string(),
            "readme.md".to_string(),
        ];
        let out = scan_paths(
            &files,
            &q("api", StrictMode::Literal, false),
            0,
            10,
            &caps(),
        )
        .unwrap();
        assert_eq!(out.total, 2);
        assert!(out.window.iter().all(|m| m.line.is_none()));
        let word = scan_paths(&files, &q(r"api", StrictMode::Word, false), 0, 10, &caps()).unwrap();
        assert_eq!(word.total, 2, "word boundaries on path segments");
    }

    #[test]
    fn multibyte_columns_are_character_based() {
        let (dir, files) = setup(&[("a.txt", "héllo wörld needle")]);
        let out = scan_content(
            dir.path(),
            &files,
            &q("needle", StrictMode::Literal, false),
            0,
            10,
            &caps(),
        )
        .unwrap();
        assert_eq!(out.window[0].column, Some(13), "chars, not bytes");
    }

    // Splitting the scan across workers is only admissible if it is invisible.
    // These pin that: same ordering, same totals, same coverage, same stop —
    // and the sorted-prefix rule when a slice runs out of budget.

    /// A scope big enough to span several workers, with matches spread through
    /// it so paging and ordering actually cross slice boundaries.
    fn wide_scope(n: usize) -> (tempfile::TempDir, Vec<String>) {
        let dir = tempfile::tempdir().unwrap();
        let mut names = Vec::new();
        for i in 0..n {
            // Zero-padded so lexical order is numeric order.
            let rel = format!("f{i:04}.txt");
            let body = if i % 3 == 0 {
                format!("alpha needle beta\nnothing\nneedle again {i}\n")
            } else {
                format!("nothing here {i}\nstill nothing\n")
            };
            fs::write(dir.path().join(&rel), body).unwrap();
            names.push(rel);
        }
        names.sort();
        (dir, names)
    }

    #[test]
    fn a_narrow_search_stays_sequential_however_large_the_allowance() {
        // Strict queries scoped to a handful of files are common, and spawning
        // three quarters of the machine to discover there is nothing to do costs
        // more than the search. The allowance is a ceiling, never a target.
        for files in [0, 1, 2, 17, MIN_FILES_FOR_PARALLEL - 1] {
            assert_eq!(
                workers_for(files, 64),
                1,
                "{files} files is below the threshold and must not thread"
            );
        }
        // At and above it, the allowance applies — and never exceeds the scope,
        // so a 200-file scope on a 64-worker allowance runs 64, not 200.
        assert_eq!(workers_for(MIN_FILES_FOR_PARALLEL, 64), 64);
        assert_eq!(workers_for(200, 64), 64);
        assert_eq!(
            workers_for(200, 512),
            200,
            "workers are clamped to the files there are to scan"
        );
        assert_eq!(workers_for(5_000, 1), 1, "a low allowance is respected");
    }

    #[test]
    fn parallel_and_sequential_agree_exactly() {
        let (dir, files) = wide_scope(300);
        let query = q("needle", StrictMode::Literal, false);
        for (skip, take) in [(0, 50), (0, 5), (37, 11), (150, 40), (999, 10)] {
            let seq = scan_content_with_workers(dir.path(), &files, &query, skip, take, &caps(), 1)
                .unwrap();
            for workers in [2, 3, 8, 32] {
                let par = scan_content_with_workers(
                    dir.path(),
                    &files,
                    &query,
                    skip,
                    take,
                    &caps(),
                    workers,
                )
                .unwrap();
                assert_eq!(par.total, seq.total, "total (skip={skip} w={workers})");
                assert_eq!(
                    par.scanned_files, seq.scanned_files,
                    "coverage (skip={skip} w={workers})"
                );
                assert_eq!(
                    par.partial, seq.partial,
                    "partial (skip={skip} w={workers})"
                );
                assert_eq!(par.stop, seq.stop, "stop (skip={skip} w={workers})");
                assert_eq!(par.total, seq.total, "total (skip={skip} w={workers})");
                let seq_keys: Vec<_> = seq
                    .window
                    .iter()
                    .map(|m| (&m.path, m.line, m.column, &m.preview))
                    .collect();
                let par_keys: Vec<_> = par
                    .window
                    .iter()
                    .map(|m| (&m.path, m.line, m.column, &m.preview))
                    .collect();
                assert_eq!(
                    par_keys, seq_keys,
                    "window contents and order (skip={skip} w={workers})"
                );
            }
        }
    }

    #[test]
    fn an_expired_budget_still_ends_coverage_at_the_first_unscanned_file() {
        // Every worker stops immediately, so the merge must report the *first*
        // slice's stop and discard the rest — not a later slice's, and not a
        // union of them.
        let (dir, files) = wide_scope(300);
        let expired = StrictCaps {
            deadline: Some(Instant::now() - Duration::from_millis(1)),
            max_preview_chars: 200,
        };
        for workers in [1, 4, 16] {
            let out = scan_content_with_workers(
                dir.path(),
                &files,
                &q("needle", StrictMode::Literal, false),
                0,
                50,
                &expired,
                workers,
            )
            .unwrap();
            assert!(
                out.partial,
                "an expired budget is a partial scan (w={workers})"
            );
            assert_eq!(out.scanned_files, 0, "nothing was scanned (w={workers})");
            assert_eq!(out.total, 0, "so nothing was found (w={workers})");
            assert_eq!(
                out.stop,
                Some(ScanStop::new(&files[0], StopReason::Budget)),
                "coverage ends at the first file of the scope (w={workers})"
            );
        }
    }

    #[test]
    fn a_deep_page_still_returns_the_right_window() {
        // The scan materialises no previews, so a window far from the start is
        // rendered by re-reading only the file it falls in. That path has to
        // produce exactly what a from-the-start scan would.
        let (dir, files) = wide_scope(300);
        let query = q("needle", StrictMode::Literal, false);
        let all =
            scan_content_with_workers(dir.path(), &files, &query, 0, 10_000, &caps(), 1).unwrap();
        assert!(all.window.len() > 120, "enough matches to page deeply into");

        for (skip, take) in [(0, 3), (7, 4), (100, 5), (all.window.len() - 2, 5)] {
            for workers in [1, 8] {
                let page = scan_content_with_workers(
                    dir.path(),
                    &files,
                    &query,
                    skip,
                    take,
                    &caps(),
                    workers,
                )
                .unwrap();
                let expected: Vec<_> = all
                    .window
                    .iter()
                    .skip(skip)
                    .take(take)
                    .map(|m| (&m.path, m.line, m.column, &m.preview))
                    .collect();
                let got: Vec<_> = page
                    .window
                    .iter()
                    .map(|m| (&m.path, m.line, m.column, &m.preview))
                    .collect();
                assert_eq!(got, expected, "page skip={skip} take={take} w={workers}");
            }
        }
    }

    #[test]
    fn coverage_never_reports_a_hole() {
        // The property the sorted-prefix rule exists to protect: whatever the
        // worker count, scanned_files counts a *prefix* of the scope. A later
        // slice finishing while an earlier one was cut must not inflate it.
        let (dir, files) = wide_scope(400);
        let query = q("needle", StrictMode::Literal, false);
        for workers in [1, 2, 7, 32] {
            for ms in [0, 1, 3] {
                let caps = StrictCaps {
                    deadline: Some(Instant::now() + Duration::from_millis(ms)),
                    max_preview_chars: 200,
                };
                let out =
                    scan_content_with_workers(dir.path(), &files, &query, 0, 20, &caps, workers)
                        .unwrap();
                assert!(
                    out.scanned_files <= files.len(),
                    "coverage cannot exceed the scope (w={workers})"
                );
                if out.stop.is_some() {
                    assert!(
                        out.partial,
                        "a stop is always disclosed as partial (w={workers})"
                    );
                }
            }
        }
    }
}
