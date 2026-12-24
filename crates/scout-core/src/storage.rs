//! `.glider/scout/` storage layout (scout-architecture.md, Storage).
//!
//! Creating the layout is scout's first workspace write, so it runs git
//! self-exclusion first — the invariant-1 ordering: exclusion is a
//! precondition of the write, not a follow-up.

use crate::git_exclude::{ExcludeOutcome, ensure_glider_excluded};
use std::io;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct ScoutPaths {
    pub root: PathBuf,
    pub scout_dir: PathBuf,
    pub index_dir: PathBuf,
    /// B4 semantic embedding index (`.glider/scout/vectors/`).
    pub vectors_dir: PathBuf,
    pub config_path: PathBuf,
}

impl ScoutPaths {
    pub fn new(root: &Path) -> Self {
        let scout_dir = root.join(".glider").join("scout");
        ScoutPaths {
            root: root.to_path_buf(),
            index_dir: scout_dir.join("index"),
            vectors_dir: scout_dir.join("vectors"),
            config_path: scout_dir.join("config.toml"),
            scout_dir,
        }
    }

    /// Create the on-disk layout, self-excluding first. Returns the exclude
    /// outcome so the caller can log a warning on `Failed` (and nothing
    /// else — a failed exclusion never blocks indexing).
    pub fn ensure_layout(&self) -> io::Result<ExcludeOutcome> {
        let exclude = ensure_glider_excluded(&self.root);
        std::fs::create_dir_all(&self.index_dir)?;
        Ok(exclude)
    }

    /// Total bytes of scout state on disk (for `server_status.storeBytes`).
    ///
    /// Uses each entry's *symlink* metadata (`DirEntry::file_type`, which does
    /// not follow links) and only recurses into real directories, so a symlink
    /// under `.glider/scout/` — including one that points back up the tree —
    /// cannot cause the walk to follow it into unbounded recursion. A symlink
    /// itself contributes its own small size, never its target's.
    pub fn store_bytes(&self) -> u64 {
        fn dir_size(dir: &Path) -> u64 {
            std::fs::read_dir(dir)
                .into_iter()
                .flatten()
                .flatten()
                .map(|entry| match entry.file_type() {
                    Ok(ft) if ft.is_dir() => dir_size(&entry.path()),
                    // Files and symlinks: their own (non-followed) size.
                    Ok(_) => entry.metadata().map(|m| m.len()).unwrap_or(0),
                    Err(_) => 0,
                })
                .sum()
        }
        dir_size(&self.scout_dir)
    }

    /// Seconds since scout last wrote anything under its state directory.
    ///
    /// A store that has not been written in days while the process burns CPU
    /// is the clearest sign that work is producing no index output. In the
    /// reported incident that fact was only visible from the
    /// filesystem, never from the API. `None` when nothing has been written
    /// yet, or when the clock cannot be read.
    pub fn seconds_since_store_write(&self) -> Option<u64> {
        fn newest_write(dir: &Path) -> Option<std::time::SystemTime> {
            std::fs::read_dir(dir)
                .into_iter()
                .flatten()
                .flatten()
                .filter_map(|entry| match entry.file_type() {
                    // Same symlink discipline as store_bytes: never follow one.
                    Ok(ft) if ft.is_dir() => newest_write(&entry.path()),
                    Ok(_) => entry.metadata().ok().and_then(|m| m.modified().ok()),
                    Err(_) => None,
                })
                .max()
        }

        newest_write(&self.scout_dir)
            .and_then(|written| std::time::SystemTime::now().duration_since(written).ok())
            .map(|age| age.as_secs())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn layout_created_and_exclusion_runs_first() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join(".git")).unwrap();

        let paths = ScoutPaths::new(dir.path());
        let outcome = paths.ensure_layout().unwrap();

        assert!(matches!(outcome, ExcludeOutcome::Added(_)));
        assert!(paths.index_dir.is_dir());
        let exclude = fs::read_to_string(dir.path().join(".git/info/exclude")).unwrap();
        assert!(exclude.lines().any(|l| l.trim() == ".glider/"));
    }

    #[test]
    fn layout_outside_git_still_created() {
        let dir = tempfile::tempdir().unwrap();
        let paths = ScoutPaths::new(dir.path());
        let outcome = paths.ensure_layout().unwrap();
        assert_eq!(outcome, ExcludeOutcome::NotAGitRepo);
        assert!(paths.index_dir.is_dir());
    }

    #[test]
    fn store_bytes_sums_recursively() {
        let dir = tempfile::tempdir().unwrap();
        let paths = ScoutPaths::new(dir.path());
        paths.ensure_layout().unwrap();
        fs::write(paths.index_dir.join("a.bin"), vec![0u8; 100]).unwrap();
        fs::create_dir_all(paths.scout_dir.join("recall")).unwrap();
        fs::write(paths.scout_dir.join("recall/b.bin"), vec![0u8; 50]).unwrap();
        assert_eq!(paths.store_bytes(), 150);
    }
}
