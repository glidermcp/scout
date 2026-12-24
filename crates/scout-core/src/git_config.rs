//! Reading a repository's own git plumbing — without a git binary.
//!
//! Two things scout needs from the repository it indexes: **where the git
//! directory is** (so [`crate::git_exclude`] writes `info/exclude` in the right
//! place, in a linked worktree or submodule as well as a plain clone), and
//! **whether git is case-folding ignore matching** (`core.ignorecase`).
//!
//! ## Why `core.ignorecase` is scout's business
//!
//! Git stamps `core.ignorecase` into the **repository-local** config at `init`
//! and `clone`, after probing the filesystem: `true` on Windows and on a
//! case-insensitive macOS volume, `false` on a case-sensitive one. From then on
//! git matches `.gitignore` patterns case-insensitively. So a repository whose
//! `.gitignore` says `/Initech/packages` while the directory on disk is
//! `Initech/Packages/` is entirely ignored by git — and, until this module
//! existed, entirely indexed by scout: 286 restored NuGet XML doc files, 105 MB,
//! four of them in the five costliest files in the semantic store.
//!
//! Ripgrep does not read git config at all, so this is a deliberate, narrow
//! departure from "whatever rg does". The justification is that the two tools
//! make different claims: rg is a foreground tool a person points at a
//! directory, while scout is a resident index whose `server_status` asserts a
//! file count *for the repository*. Disagreeing with `git check-ignore` about
//! what the repository contains is not a difference of opinion about scope.
//!
//! ## What is deliberately not read
//!
//! Only repository configuration. Not `~/.gitconfig`, not the system config,
//! and not `include`/`includeIf` directives. `core.ignorecase` is written
//! locally by git itself on every `init`/`clone`, and git's own documentation
//! tells users not to set it by hand, so the local file is the answer in every
//! case scout has met. `gitignore-case-insensitive` in `.glider/scout/config.toml`
//! is the escape hatch for the rest, and it wins over anything detected here.
//!
//! Repository configuration means **two** files, not one. When
//! `extensions.worktreeConfig` is enabled, `<git dir>/config.worktree` overrides
//! the common `config` for any key, and `git config --worktree core.ignorecase
//! true` puts one there. Verified against git rather than assumed: with the
//! common config saying `false` and a worktree config saying `true`, `git config
//! core.ignorecase` in that worktree answers `true`.

use std::fs;
use std::path::{Path, PathBuf};

/// Whether git case-folds ignore matching in the repository containing `root`.
///
/// `None` means **no signal** — no repository, no readable config, or no
/// `core.ignorecase` key — and is not the same claim as `Some(false)`, which is
/// a repository that positively recorded case sensitivity. The caller reports
/// the difference (`server_status.membership.gitignoreCaseSource`), because "not
/// folding" has a different remedy in each case.
pub fn ignores_case(root: &Path) -> Option<bool> {
    let git_dir = resolve_git_dir(root).ok()??;
    let common_dir = resolve_common_dir(&git_dir).ok()?;
    let common = fs::read_to_string(common_dir.join("config")).ok()?;

    // The per-worktree config wins where the extension enables it, exactly as it
    // does for git. Only the extension's own value is read from the common file;
    // the override itself lives in this worktree's git dir, not the shared one.
    if config_bool(&common, "extensions", "worktreeconfig") == Some(true)
        && let Ok(worktree) = fs::read_to_string(git_dir.join("config.worktree"))
        && let Some(overridden) = config_bool(&worktree, "core", "ignorecase")
    {
        return Some(overridden);
    }
    config_bool(&common, "core", "ignorecase")
}

/// Read a boolean variable from `[section]` of git config `text`. `None` when
/// the key is absent or its value is not a git boolean.
///
/// Section and key names are case-insensitive, and the **last** assignment wins
/// — both git's rules. A `[core "subsection"]` header is not `[core]`.
fn config_bool(text: &str, section: &str, key: &str) -> Option<bool> {
    let mut in_section = false;
    let mut found = None;
    for raw in text.lines() {
        let mut line = raw.trim();
        if let Some(rest) = line.strip_prefix('[') {
            let Some(end) = rest.find(']') else {
                continue;
            };
            in_section = rest[..end].trim().eq_ignore_ascii_case(section);
            // Git accepts a variable on the header's own line: `[core] key = v`.
            line = rest[end + 1..].trim();
            if line.is_empty() {
                continue;
            }
        }
        if !in_section {
            continue;
        }
        let line = strip_comment(line);
        let (name, value) = match line.split_once('=') {
            Some((name, value)) => (name.trim(), Some(unquote(value.trim()))),
            // A bare key is git's spelling of `true`.
            None => (line.trim(), None),
        };
        if name.eq_ignore_ascii_case(key) {
            found = git_bool(value.as_deref()).or(found);
        }
    }
    found
}

/// Git's boolean spellings (`git_parse_maybe_bool`). `None` is a *bare* key,
/// which git reads as true; an assignment with an empty value reads as false.
///
/// After the keywords, git falls back to reading the value as an **integer**,
/// where any nonzero value is true. Verified against git rather than assumed:
/// `core.ignorecase = 2` and `= -1` both answer `true` to `git config --bool`,
/// and `= 0` answers `false`. Rejecting those would leave scout case-sensitive
/// in a repository git is folding, which is the whole defect in issue #287.
fn git_bool(value: Option<&str>) -> Option<bool> {
    let Some(value) = value else {
        return Some(true); // a bare key
    };
    for (word, answer) in [
        ("true", true),
        ("yes", true),
        ("on", true),
        ("false", false),
        ("no", false),
        ("off", false),
        ("", false), // `key =` with nothing after it
    ] {
        if value.eq_ignore_ascii_case(word) {
            return Some(answer);
        }
    }
    value.parse::<i64>().ok().map(|n| n != 0)
}

/// Drop a trailing `#`/`;` comment, ignoring one inside a quoted value.
fn strip_comment(line: &str) -> &str {
    let mut quoted = false;
    for (i, c) in line.char_indices() {
        match c {
            '"' => quoted = !quoted,
            '#' | ';' if !quoted => return line[..i].trim_end(),
            _ => {}
        }
    }
    line
}

/// Strip the surrounding quotes git allows around a value.
fn unquote(value: &str) -> String {
    match value.strip_prefix('"').and_then(|v| v.strip_suffix('"')) {
        Some(inner) => inner.to_string(),
        None => value.to_string(),
    }
}

/// Find the git directory governing `root`, walking up parent directories
/// like git does. `Ok(None)` when no `.git` is found.
pub(crate) fn resolve_git_dir(root: &Path) -> Result<Option<PathBuf>, String> {
    let mut current = Some(root);
    while let Some(dir) = current {
        let dot_git = dir.join(".git");
        if dot_git.is_dir() {
            return Ok(Some(dot_git));
        }
        if dot_git.is_file() {
            return resolve_gitdir_file(dir, &dot_git).map(Some);
        }
        current = dir.parent();
    }
    Ok(None)
}

/// Parse a `.git` *file* (linked worktree / submodule): `gitdir: <path>`,
/// where the path may be relative to the directory containing the file.
fn resolve_gitdir_file(containing_dir: &Path, dot_git_file: &Path) -> Result<PathBuf, String> {
    let text = fs::read_to_string(dot_git_file)
        .map_err(|e| format!("read {}: {e}", dot_git_file.display()))?;
    let target = text
        .lines()
        .find_map(|line| line.strip_prefix("gitdir:"))
        .map(str::trim)
        .ok_or_else(|| format!("{} has no gitdir line", dot_git_file.display()))?;
    let path = PathBuf::from(target);
    let resolved = if path.is_absolute() {
        path
    } else {
        containing_dir.join(path)
    };
    dunce::canonicalize(&resolved)
        .map_err(|e| format!("resolve gitdir {}: {e}", resolved.display()))
}

/// Resolve the *common* git dir: a linked worktree's git dir contains a
/// `commondir` file pointing (usually relatively) at the shared dir where
/// `info/exclude` and the repository `config` actually live. A primary worktree
/// has no `commondir`.
pub(crate) fn resolve_common_dir(git_dir: &Path) -> Result<PathBuf, String> {
    let commondir_file = git_dir.join("commondir");
    if !commondir_file.is_file() {
        return Ok(git_dir.to_path_buf());
    }
    let text = fs::read_to_string(&commondir_file)
        .map_err(|e| format!("read {}: {e}", commondir_file.display()))?;
    let target = text.trim();
    let path = PathBuf::from(target);
    let resolved = if path.is_absolute() {
        path
    } else {
        git_dir.join(path)
    };
    dunce::canonicalize(&resolved)
        .map_err(|e| format!("resolve commondir {}: {e}", resolved.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_config(git_dir: &Path, body: &str) {
        fs::create_dir_all(git_dir).unwrap();
        fs::write(git_dir.join("config"), body).unwrap();
    }

    #[test]
    fn reads_core_ignorecase_from_a_plain_clone() {
        let repo = tempfile::tempdir().unwrap();
        write_config(
            &repo.path().join(".git"),
            "[core]\n\trepositoryformatversion = 0\n\tignorecase = true\n",
        );
        assert_eq!(ignores_case(repo.path()), Some(true));
    }

    #[test]
    fn a_repository_that_says_false_is_not_folded() {
        let repo = tempfile::tempdir().unwrap();
        write_config(&repo.path().join(".git"), "[core]\n\tignorecase = false\n");
        assert_eq!(ignores_case(repo.path()), Some(false));
    }

    /// The conservative default: fold only on a positive signal, so a workspace
    /// that is not a repository — or a repository that never recorded the key —
    /// keeps exactly the ripgrep semantics it had before this module existed.
    #[test]
    fn no_repo_no_config_and_no_key_all_mean_no_folding() {
        let plain = tempfile::tempdir().unwrap();
        assert_eq!(ignores_case(plain.path()), None, "not a git repository");

        let empty_git = tempfile::tempdir().unwrap();
        fs::create_dir_all(empty_git.path().join(".git")).unwrap();
        assert_eq!(ignores_case(empty_git.path()), None, "no config file");

        let no_key = tempfile::tempdir().unwrap();
        write_config(&no_key.path().join(".git"), "[core]\n\tbare = false\n");
        assert_eq!(ignores_case(no_key.path()), None, "config without the key");
    }

    #[test]
    fn resolves_through_a_linked_worktree_to_the_common_config() {
        // `core.ignorecase` lives in the COMMON dir's config, shared by every
        // worktree — the linked worktree's own git dir has no `config`.
        let base = tempfile::tempdir().unwrap();
        let main_git = base.path().join("main").join(".git");
        write_config(&main_git, "[core]\n\tignorecase = true\n");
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

        assert_eq!(ignores_case(&worktree), Some(true));
    }

    #[test]
    fn resolves_a_submodule_through_its_relative_gitdir() {
        let base = tempfile::tempdir().unwrap();
        let module_git = base.path().join(".git").join("modules").join("sub");
        write_config(&module_git, "[core]\n\tignorecase = true\n");
        let sub = base.path().join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join(".git"), "gitdir: ../.git/modules/sub\n").unwrap();

        assert_eq!(ignores_case(&sub), Some(true));
    }

    #[test]
    fn a_nested_directory_finds_the_enclosing_repository() {
        let repo = tempfile::tempdir().unwrap();
        write_config(&repo.path().join(".git"), "[core]\n\tignorecase = true\n");
        let nested = repo.path().join("src").join("deep");
        fs::create_dir_all(&nested).unwrap();
        assert_eq!(ignores_case(&nested), Some(true));
    }

    #[test]
    fn git_boolean_spellings() {
        for yes in ["true", "TRUE", "yes", "Yes", "on", "ON", "1"] {
            assert_eq!(
                config_bool(
                    &format!("[core]\n\tignorecase = {yes}\n"),
                    "core",
                    "ignorecase"
                ),
                Some(true),
                "{yes}"
            );
        }
        for no in ["false", "FALSE", "no", "No", "off", "OFF", "0"] {
            assert_eq!(
                config_bool(
                    &format!("[core]\n\tignorecase = {no}\n"),
                    "core",
                    "ignorecase"
                ),
                Some(false),
                "{no}"
            );
        }
        // A bare key is `true`; an assignment with nothing after it is `false`.
        assert_eq!(
            config_bool("[core]\n\tignorecase\n", "core", "ignorecase"),
            Some(true)
        );
        assert_eq!(
            config_bool("[core]\n\tignorecase =\n", "core", "ignorecase"),
            Some(false)
        );
        // Not a boolean at all: no signal rather than a guess.
        assert_eq!(
            config_bool("[core]\n\tignorecase = maybe\n", "core", "ignorecase"),
            None
        );
    }

    /// Git falls back to reading a boolean as an integer, where any nonzero
    /// value is true. Confirmed against the git binary before this was written:
    /// `core.ignorecase = 2` and `= -1` both answer `true` to
    /// `git config --bool`, `= 0` answers `false`.
    ///
    /// Treating `2` as "not a boolean" left scout case-sensitive in a repository
    /// git was folding — the exact defect of issue #287, reached by a different
    /// route.
    #[test]
    fn a_nonzero_integer_is_true_exactly_as_git_reads_it() {
        for (value, expected) in [
            ("2", true),
            ("-1", true),
            ("42", true),
            ("1", true),
            ("0", false),
        ] {
            assert_eq!(
                config_bool(
                    &format!("[core]\n\tignorecase = {value}\n"),
                    "core",
                    "ignorecase"
                ),
                Some(expected),
                "core.ignorecase = {value}"
            );
        }
        // Still not a boolean, and still no signal rather than a guess.
        assert_eq!(
            config_bool("[core]\n\tignorecase = maybe\n", "core", "ignorecase"),
            None
        );
    }

    /// `extensions.worktreeConfig` makes `<git dir>/config.worktree` override the
    /// common config, for **any** key rather than a privileged few.
    ///
    /// Confirmed against the git binary: with the common config holding
    /// `ignorecase = false` and a worktree config holding `true`, `git config
    /// core.ignorecase` inside that worktree answers `true`. An earlier version
    /// of this module documented the opposite and read only the common file, so
    /// a linked worktree stayed case-sensitive in scout while git folded it.
    #[test]
    fn a_worktree_config_overrides_the_common_one_where_the_extension_is_on() {
        let base = tempfile::tempdir().unwrap();
        let main_git = base.path().join("main").join(".git");
        write_config(
            &main_git,
            "[core]\n\tignorecase = false\n[extensions]\n\tworktreeConfig = true\n",
        );
        let wt_git_dir = main_git.join("worktrees").join("wt");
        fs::create_dir_all(&wt_git_dir).unwrap();
        fs::write(wt_git_dir.join("commondir"), "../..\n").unwrap();
        fs::write(
            wt_git_dir.join("config.worktree"),
            "[core]\n\tignorecase = true\n",
        )
        .unwrap();

        let worktree = base.path().join("wt");
        fs::create_dir_all(&worktree).unwrap();
        fs::write(
            worktree.join(".git"),
            format!("gitdir: {}\n", wt_git_dir.display()),
        )
        .unwrap();

        assert_eq!(
            ignores_case(&worktree),
            Some(true),
            "the worktree's own value wins"
        );
        // And the main worktree, which shares the common config, does not.
        assert_eq!(ignores_case(&base.path().join("main")), Some(false));
    }

    /// Without the extension the file is inert, exactly as git treats it.
    #[test]
    fn a_worktree_config_is_ignored_when_the_extension_is_off() {
        let base = tempfile::tempdir().unwrap();
        let main_git = base.path().join("main").join(".git");
        write_config(&main_git, "[core]\n\tignorecase = false\n");
        let wt_git_dir = main_git.join("worktrees").join("wt");
        fs::create_dir_all(&wt_git_dir).unwrap();
        fs::write(wt_git_dir.join("commondir"), "../..\n").unwrap();
        fs::write(
            wt_git_dir.join("config.worktree"),
            "[core]\n\tignorecase = true\n",
        )
        .unwrap();
        let worktree = base.path().join("wt");
        fs::create_dir_all(&worktree).unwrap();
        fs::write(
            worktree.join(".git"),
            format!("gitdir: {}\n", wt_git_dir.display()),
        )
        .unwrap();

        assert_eq!(ignores_case(&worktree), Some(false));
    }

    #[test]
    fn section_and_key_names_are_case_insensitive() {
        assert_eq!(
            config_bool("[Core]\n\tIgnoreCase = true\n", "core", "ignorecase"),
            Some(true)
        );
    }

    #[test]
    fn a_subsection_is_not_the_core_section() {
        // `[core "x"]` is a different section, and its variables must not leak
        // into `core.*`.
        assert_eq!(
            config_bool(
                "[core \"sub\"]\n\tignorecase = true\n",
                "core",
                "ignorecase"
            ),
            None
        );
        // Nor may a following section's variable be read as core's.
        assert_eq!(
            config_bool(
                "[core]\n[remote \"origin\"]\n\tignorecase = true\n",
                "core",
                "ignorecase"
            ),
            None
        );
    }

    #[test]
    fn accepts_a_variable_on_the_section_header_line() {
        assert_eq!(
            config_bool("[core] ignorecase = true\n", "core", "ignorecase"),
            Some(true)
        );
    }

    #[test]
    fn comments_and_quotes() {
        assert_eq!(
            config_bool(
                "[core]\n\tignorecase = true # set by clone\n",
                "core",
                "ignorecase"
            ),
            Some(true)
        );
        assert_eq!(
            config_bool(
                "[core]\n\tignorecase = false ; probed\n",
                "core",
                "ignorecase"
            ),
            Some(false)
        );
        assert_eq!(
            config_bool("[core]\n\tignorecase = \"true\"\n", "core", "ignorecase"),
            Some(true)
        );
        assert_eq!(
            config_bool("[core]\n#\tignorecase = true\n", "core", "ignorecase"),
            None,
            "a commented-out line assigns nothing"
        );
    }

    #[test]
    fn the_last_assignment_wins() {
        assert_eq!(
            config_bool(
                "[core]\n\tignorecase = true\n[core]\n\tignorecase = false\n",
                "core",
                "ignorecase"
            ),
            Some(false)
        );
    }
}
