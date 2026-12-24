//! Workspace root resolution.
//!
//! Order (scout-architecture.md, process model): `--root` CLI argument, else
//! the client-provided MCP roots, else the git repository or worktree enclosing
//! the process cwd, else the cwd itself.
//!
//! The git step exists so one MCP entry can serve several checkouts. No literal
//! path can name two directories, so the only mechanism that works across git
//! worktrees is resolving relative to where the client started the server — and
//! clients do not all start it at the checkout root. Climbing to the enclosing
//! worktree makes an omitted `--root` right from any subdirectory.

use std::io;
use std::path::{Path, PathBuf};

/// Resolve the workspace root. Each candidate must exist and be a directory;
/// the first usable candidate wins. The result is canonicalized without the
/// Windows `\\?\` prefix (via `dunce`) so downstream formatting stays clean.
pub fn resolve_root(
    cli_root: Option<&Path>,
    mcp_roots: &[PathBuf],
    cwd: &Path,
) -> io::Result<PathBuf> {
    if let Some(root) = cli_root {
        return canonical_dir(root);
    }
    if let Some(root) = mcp_roots.first() {
        return canonical_dir(root);
    }
    match enclosing_worktree(cwd) {
        Some(worktree) => canonical_dir(&worktree),
        None => canonical_dir(cwd),
    }
}

/// The nearest ancestor of `start` (including `start`) holding a `.git` entry.
///
/// Returns the directory that *contains* `.git`, not the git directory itself.
/// That distinction is the whole point in a linked worktree, where `.git` is a
/// file pointing at the main checkout's store: the worktree must resolve to
/// itself, so each checkout indexes its own tree. A submodule resolves to the
/// submodule for the same reason.
fn enclosing_worktree(start: &Path) -> Option<PathBuf> {
    let mut current = Some(start);
    while let Some(dir) = current {
        if dir.join(".git").exists() {
            return Some(dir.to_path_buf());
        }
        current = dir.parent();
    }
    None
}

/// Resolve `path` to an absolute, symlink-free directory the way startup does:
/// `dunce::canonicalize` (not `std::fs::canonicalize`) so Windows keeps ordinary
/// `C:\repo` paths rather than the extended-length `\\?\C:\repo` form, which no
/// longer matches the roots MCP clients pass. A runtime `load` must resolve its
/// root through here so `server_status.root` and search results stay in the same
/// spelling as a server started against the same directory. Errors if the path
/// does not exist or is not a directory.
pub fn canonical_dir(path: &Path) -> io::Result<PathBuf> {
    let canonical = dunce::canonicalize(path)?;
    if !canonical.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            format!("workspace root is not a directory: {}", canonical.display()),
        ));
    }
    Ok(canonical)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_flag_beats_cwd() {
        let cli = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let resolved = resolve_root(Some(cli.path()), &[], cwd.path()).unwrap();
        assert_eq!(resolved, dunce::canonicalize(cli.path()).unwrap());
    }

    #[test]
    fn mcp_roots_beat_cwd_but_not_cli() {
        let cli = tempfile::tempdir().unwrap();
        let mcp = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let roots = vec![mcp.path().to_path_buf()];

        let with_cli = resolve_root(Some(cli.path()), &roots, cwd.path()).unwrap();
        assert_eq!(with_cli, dunce::canonicalize(cli.path()).unwrap());

        let without_cli = resolve_root(None, &roots, cwd.path()).unwrap();
        assert_eq!(without_cli, dunce::canonicalize(mcp.path()).unwrap());
    }

    #[test]
    fn falls_back_to_cwd() {
        let cwd = tempfile::tempdir().unwrap();
        let resolved = resolve_root(None, &[], cwd.path()).unwrap();
        assert_eq!(resolved, dunce::canonicalize(cwd.path()).unwrap());
    }

    #[test]
    fn climbs_from_a_subdirectory_to_the_repository_root() {
        let repo = tempfile::tempdir().unwrap();
        std::fs::create_dir(repo.path().join(".git")).unwrap();
        let nested = repo.path().join("crates").join("deep");
        std::fs::create_dir_all(&nested).unwrap();

        let resolved = resolve_root(None, &[], &nested).unwrap();
        assert_eq!(
            resolved,
            dunce::canonicalize(repo.path()).unwrap(),
            "a client that starts the server in a subdirectory still indexes the repository"
        );
    }

    #[test]
    fn a_linked_worktree_resolves_to_itself_not_the_main_checkout() {
        // The case one MCP entry across several checkouts depends on. A linked
        // worktree's `.git` is a *file* pointing at the main checkout's store;
        // resolving through it would index the wrong tree, so the containing
        // directory is what wins.
        let tmp = tempfile::tempdir().unwrap();
        let main = tmp.path().join("main");
        std::fs::create_dir_all(main.join(".git").join("worktrees").join("wt")).unwrap();
        let worktree = tmp.path().join("wt");
        let nested = worktree.join("src");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(
            worktree.join(".git"),
            format!(
                "gitdir: {}
",
                main.join(".git/worktrees/wt").display()
            ),
        )
        .unwrap();

        for start in [worktree.as_path(), nested.as_path()] {
            let resolved = resolve_root(None, &[], start).unwrap();
            assert_eq!(
                resolved,
                dunce::canonicalize(&worktree).unwrap(),
                "resolved from {}",
                start.display()
            );
        }
    }

    #[test]
    fn outside_a_repository_the_cwd_still_wins() {
        // No climbing past the point of usefulness: a non-repo directory is the
        // root, not whatever ancestor happens to hold a .git.
        let cwd = tempfile::tempdir().unwrap();
        let nested = cwd.path().join("a").join("b");
        std::fs::create_dir_all(&nested).unwrap();
        let resolved = resolve_root(None, &[], &nested).unwrap();
        assert_eq!(resolved, dunce::canonicalize(&nested).unwrap());
    }

    #[test]
    fn missing_cli_root_is_an_error() {
        let cwd = tempfile::tempdir().unwrap();
        let missing = cwd.path().join("does-not-exist");
        assert!(resolve_root(Some(&missing), &[], cwd.path()).is_err());
    }
}
