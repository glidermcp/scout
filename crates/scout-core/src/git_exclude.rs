//! Git self-exclusion: keep `.glider/` out of `git status` before scout's
//! first workspace write (scout-architecture.md, Storage + invariant 1).
//!
//! The exclude entry goes to the repository's local exclude file, resolved
//! **through the git directory** — the equivalent of
//! `git rev-parse --git-path info/exclude` — never the literal path
//! `<root>/.git/info/exclude`. In linked worktrees and submodules `.git` at
//! the root is a *file* containing `gitdir: …`, and the exclude file lives in
//! the common git dir (shared across all worktrees). No git binary is used.
//!
//! That resolution lives in [`crate::git_config`], which needs exactly the same
//! walk to read `core.ignorecase` out of the common dir's `config`.

use crate::git_config::{resolve_common_dir, resolve_git_dir};
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

const EXCLUDE_ENTRY: &str = ".glider/";
const EXCLUDE_COMMENT: &str =
    "# added by scout (glidermcp): keep scout's local state out of git status";

/// What `ensure_glider_excluded` did. Failures are reported, not raised:
/// untracked `.glider/` state is the harmless degraded state and must never
/// block indexing (plan risk 5).
#[derive(Debug, PartialEq, Eq)]
pub enum ExcludeOutcome {
    /// The entry was appended to the resolved exclude file.
    Added(PathBuf),
    /// The entry was already present.
    AlreadyPresent(PathBuf),
    /// The root is not inside a git repository; nothing was written.
    NotAGitRepo,
    /// Resolution or the write failed; the caller should warn and proceed.
    Failed(String),
}

/// Ensure `.glider/` is excluded in the repository containing `root`.
/// Idempotent; call before the first write to `.glider/scout/`.
///
/// NOTE (PR3, multi-process): the read-then-append is not interprocess-safe.
/// Two scout servers starting in one repo concurrently can both observe
/// no-entry and both append (a torn/duplicate write) since there is no file
/// lock. Single-process startup is idempotent (the entry is matched on the
/// next run). Add an advisory lock (`flock`/`LockFileEx`) around the
/// read+append when concurrent same-repo instances become supported — the
/// same interprocess-safety theme as the telemetry spool.
pub fn ensure_glider_excluded(root: &Path) -> ExcludeOutcome {
    let git_dir = match resolve_git_dir(root) {
        Ok(Some(dir)) => dir,
        Ok(None) => return ExcludeOutcome::NotAGitRepo,
        Err(e) => return ExcludeOutcome::Failed(e),
    };
    let common_dir = match resolve_common_dir(&git_dir) {
        Ok(dir) => dir,
        Err(e) => return ExcludeOutcome::Failed(e),
    };
    let exclude_path = common_dir.join("info").join("exclude");

    let existing = match fs::read_to_string(&exclude_path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return ExcludeOutcome::Failed(format!("read {}: {e}", exclude_path.display())),
    };
    if existing
        .lines()
        .map(str::trim)
        .any(|line| line == EXCLUDE_ENTRY || line == EXCLUDE_ENTRY.trim_end_matches('/'))
    {
        return ExcludeOutcome::AlreadyPresent(exclude_path);
    }

    if let Err(e) = fs::create_dir_all(exclude_path.parent().expect("exclude path has parent")) {
        return ExcludeOutcome::Failed(format!("create info dir: {e}"));
    }
    let mut appended = String::new();
    if !existing.is_empty() && !existing.ends_with('\n') {
        appended.push('\n');
    }
    appended.push_str(EXCLUDE_COMMENT);
    appended.push('\n');
    appended.push_str(EXCLUDE_ENTRY);
    appended.push('\n');

    let result = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&exclude_path)
        .and_then(|mut f| f.write_all(appended.as_bytes()));
    match result {
        Ok(()) => ExcludeOutcome::Added(exclude_path),
        Err(e) => ExcludeOutcome::Failed(format!("append {}: {e}", exclude_path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Lay out a fake primary repo: `<dir>/.git/` with nothing in it.
    fn fake_primary_repo(dir: &Path) {
        fs::create_dir_all(dir.join(".git")).unwrap();
    }

    #[test]
    fn primary_repo_appends_to_git_info_exclude() {
        let repo = tempfile::tempdir().unwrap();
        fake_primary_repo(repo.path());

        let outcome = ensure_glider_excluded(repo.path());
        let expected = repo.path().join(".git").join("info").join("exclude");
        match outcome {
            ExcludeOutcome::Added(path) => assert_eq!(path, expected),
            other => panic!("expected Added, got {other:?}"),
        }
        let text = fs::read_to_string(&expected).unwrap();
        assert!(text.lines().any(|l| l.trim() == ".glider/"));
    }

    #[test]
    fn idempotent_append() {
        let repo = tempfile::tempdir().unwrap();
        fake_primary_repo(repo.path());

        assert!(matches!(
            ensure_glider_excluded(repo.path()),
            ExcludeOutcome::Added(_)
        ));
        assert!(matches!(
            ensure_glider_excluded(repo.path()),
            ExcludeOutcome::AlreadyPresent(_)
        ));

        let exclude = repo.path().join(".git/info/exclude");
        let text = fs::read_to_string(exclude).unwrap();
        let count = text.lines().filter(|l| l.trim() == ".glider/").count();
        assert_eq!(count, 1, "entry must appear exactly once:\n{text}");
    }

    #[test]
    fn resolves_through_gitdir_file_worktree() {
        // Layout mirroring a real linked worktree:
        //   main/.git/worktrees/wt/   (worktree git dir, commondir -> ../..)
        //   wt/.git                   (file: gitdir: <main>/.git/worktrees/wt)
        let base = tempfile::tempdir().unwrap();
        let main_git = base.path().join("main").join(".git");
        let wt_git_dir = main_git.join("worktrees").join("wt");
        fs::create_dir_all(&wt_git_dir).unwrap();
        fs::write(wt_git_dir.join("commondir"), "../..\n").unwrap();

        let worktree = base.path().join("wt");
        fs::create_dir_all(&worktree).unwrap();
        fs::write(
            worktree.join(".git"),
            format!("gitdir: {}\n", wt_git_dir.display()),
        )
        .unwrap();

        let outcome = ensure_glider_excluded(&worktree);
        let expected = dunce::canonicalize(&main_git)
            .unwrap()
            .join("info")
            .join("exclude");
        match outcome {
            ExcludeOutcome::Added(path) => assert_eq!(path, expected),
            other => panic!("expected Added at common dir, got {other:?}"),
        }
        assert!(
            expected.is_file(),
            "exclude written into the COMMON git dir"
        );
    }

    #[test]
    fn handles_relative_gitdir_without_commondir() {
        // Submodule-style: .git file with a relative gitdir, no commondir.
        let base = tempfile::tempdir().unwrap();
        let module_git = base.path().join(".git").join("modules").join("sub");
        fs::create_dir_all(&module_git).unwrap();
        let sub = base.path().join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join(".git"), "gitdir: ../.git/modules/sub\n").unwrap();

        let outcome = ensure_glider_excluded(&sub);
        let expected = dunce::canonicalize(&module_git)
            .unwrap()
            .join("info")
            .join("exclude");
        assert_eq!(outcome, ExcludeOutcome::Added(expected));
    }

    #[test]
    fn no_git_repo_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            ensure_glider_excluded(dir.path()),
            ExcludeOutcome::NotAGitRepo
        );
        assert!(!dir.path().join(".git").exists());
    }

    #[test]
    fn finds_git_dir_in_ancestor() {
        let repo = tempfile::tempdir().unwrap();
        fake_primary_repo(repo.path());
        let nested = repo.path().join("src").join("deep");
        fs::create_dir_all(&nested).unwrap();

        let outcome = ensure_glider_excluded(&nested);
        assert!(matches!(outcome, ExcludeOutcome::Added(_)));
    }

    #[test]
    fn preserves_existing_exclude_content() {
        let repo = tempfile::tempdir().unwrap();
        fake_primary_repo(repo.path());
        let info = repo.path().join(".git/info");
        fs::create_dir_all(&info).unwrap();
        fs::write(info.join("exclude"), "existing-pattern\n").unwrap();

        assert!(matches!(
            ensure_glider_excluded(repo.path()),
            ExcludeOutcome::Added(_)
        ));
        let text = fs::read_to_string(info.join("exclude")).unwrap();
        assert!(text.starts_with("existing-pattern\n"));
        assert!(text.lines().any(|l| l.trim() == ".glider/"));
    }
}
