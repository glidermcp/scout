//! Workspace membership: which files scout indexes and searches.
//!
//! Contract (scout-architecture.md, watcher/freshness): `.gitignore`,
//! `.ignore`, and global git excludes via the `ignore` crate — matching
//! ripgrep's behavior so strict search agrees with what developers expect from
//! `rg`, **plus git's `core.ignorecase`, which rg cannot honor** because it
//! never reads git config. `.git/`, `.glider/` (scout's own state), and
//! `.glider-trace/` (GliderTrace's) are always excluded regardless of ignore
//! files.
//!
//! The one departure from rg is deliberate and narrow: on Windows and on a
//! case-insensitive macOS volume git matches ignore patterns case-insensitively,
//! so a `.gitignore` reading `packages/` excludes a `Packages/` directory. A
//! case-sensitive scout indexed 105 MB of restored NuGet packages that git had
//! ignored, in every tier. [`crate::git_config`] carries the
//! reasoning; [`ScoutConfig::folds_gitignore_case`] is the resolved answer, and
//! **every matcher built here must be given it** or the walker and the watcher
//! stop agreeing.

use crate::config::ScoutConfig;
use ignore::WalkBuilder;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use ignore::overrides::OverrideBuilder;
use std::path::Path;

/// Directories scout never enters, independent of ignore files.
///
/// `.glider` is scout's own state. `.glider-trace` is GliderTrace's, and it is
/// the same class of self-exclusion: a sibling product's runtime state - trace
/// sessions, dumps, counters - is machine output, not source, and it is not
/// gitignored in every workspace that has one. Without this scout walks and
/// indexes it.
const ALWAYS_EXCLUDED: &[&str] = &[".glider", ".glider-trace", ".git"];

/// Configure the shared walk builder rooted at `root` — ripgrep semantics plus
/// scout's self-exclusion, hidden policy, and user-configured extra globs. Both
/// the full walk and the pruned subtree walk build from this, so their ignore
/// decisions are identical by construction.
fn configure_builder(root: &Path, config: &ScoutConfig) -> Result<WalkBuilder, ignore::Error> {
    let fold_case = config.folds_gitignore_case();

    let mut overrides = OverrideBuilder::new(root);
    // Before the first `add`: the glob compiles its case sensitivity in, so a
    // flag set afterwards reaches nothing already added.
    //
    // `ALWAYS_EXCLUDED` folds with everything else, which is deliberate. These
    // are product-state directories rather than git rules, so folding them on
    // git's say-so looks wrong — but git *derives* `core.ignorecase` by probing
    // the filesystem at `init`/`clone`, so a true here means the filesystem
    // itself folds case. On such a filesystem `.Glider/` and `.glider/` are one
    // directory: `ScoutPaths` writes to `root/.glider`, and if the name on disk
    // happens to be `.Glider` a case-sensitive `!.glider/` misses it and scout
    // indexes its own store — the runaway of issue #272. Folding is the
    // protective direction, and the case it gets wrong (a hand-set
    // `core.ignorecase = true` on a case-sensitive filesystem, holding tracked
    // source in a directory named `.Glider`) is one git's own documentation
    // advises against creating.
    overrides.case_insensitive(fold_case)?;
    for dir in ALWAYS_EXCLUDED {
        // In override syntax a leading `!` means "ignore this pattern".
        overrides.add(&format!("!{dir}/"))?;
    }
    for glob in &config.ignore {
        overrides.add(&format!("!{glob}"))?;
    }
    let overrides = overrides.build()?;

    let mut builder = WalkBuilder::new(root);
    builder
        .overrides(overrides)
        // Fold `.gitignore`/`.ignore` matching exactly where git does. The
        // overrides above take the same setting: one resolved answer for every
        // layer, so no path can be admitted by one matcher and rejected by
        // another.
        .ignore_case_insensitive(fold_case)
        // An always-on indexer has no interactive `--hidden` escape, so by
        // default scout indexes hidden files/dirs (`config.index_hidden`,
        // default true) — users expect to search `.github/`, `.vscode/`,
        // `.env.example`, etc. `.gitignore` still excludes dot-junk, and
        // `.git`/`.glider` stay excluded via `ALWAYS_EXCLUDED` above regardless
        // of this flag. `index-hidden = false` restores rg's default scope.
        .hidden(!config.index_hidden)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .ignore(true) // .ignore files
        .require_git(false); // .gitignore semantics even outside a repo, like rg
    Ok(builder)
}

/// Build the workspace walker rooted at `root`, honoring ripgrep semantics
/// plus scout's self-exclusion and any user-configured extra ignore globs.
pub fn workspace_walker(root: &Path, config: &ScoutConfig) -> Result<ignore::Walk, ignore::Error> {
    Ok(configure_builder(root, config)?.build())
}

/// Collect all indexable file paths (workspace-relative, forward-slash).
/// Directories and walk errors are skipped; an unreadable subtree must not
/// fail workspace enumeration.
pub fn workspace_files(root: &Path, config: &ScoutConfig) -> Result<Vec<String>, ignore::Error> {
    let walker = workspace_walker(root, config)?;
    let mut files: Vec<String> = walker
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_some_and(|t| t.is_file()))
        .filter_map(|entry| crate::paths::to_workspace_relative(root, entry.path()))
        .collect();
    files.sort();
    Ok(files)
}

/// A `.gitignore`/`.ignore` file — its edits re-scope the directory it governs,
/// so the watcher forwards its events even when it would not be indexed.
fn is_ignore_control_file(rel: &str) -> bool {
    let base = rel.rsplit_once('/').map_or(rel, |(_, name)| name);
    matches!(base, ".gitignore" | ".ignore")
}

/// Whether the workspace-relative path `rel` is at or under directory `dir`
/// (`dir == ""` means the workspace root — everything is under it).
fn is_under(rel: &str, dir: &str) -> bool {
    dir.is_empty() || rel == dir || rel.starts_with(&format!("{dir}/"))
}

/// Whether `rel` is `dir` or an ancestor directory of it — i.e. the walk must
/// descend through `rel` to reach `dir`.
fn is_ancestor_or_self(rel: &str, dir: &str) -> bool {
    rel.is_empty() || rel == dir || dir.starts_with(&format!("{rel}/"))
}

/// Collect indexable files under the given subtree directories, pruning the
/// walk to just those subtrees. Rooted at the workspace `root` (so overrides,
/// nested `.gitignore`, and the hidden policy apply exactly as the full walk),
/// with `filter_entry` skipping any directory that is neither an ancestor of
/// nor under one of `subtree_dirs`. Result is unsorted (callers merge into a
/// set). `subtree_dirs` are workspace-relative, forward-slash, non-empty.
pub fn walk_subtrees(
    root: &Path,
    config: &ScoutConfig,
    subtree_dirs: &[String],
) -> Result<Vec<String>, ignore::Error> {
    let mut builder = configure_builder(root, config)?;
    let root_pb = root.to_path_buf();
    let dirs: Vec<String> = subtree_dirs.to_vec();
    builder.filter_entry(move |entry| {
        // Always keep the walk root itself so traversal can begin.
        if entry.depth() == 0 {
            return true;
        }
        match crate::paths::to_workspace_relative(&root_pb, entry.path()) {
            Some(rel) => dirs
                .iter()
                .any(|dir| is_under(&rel, dir) || is_ancestor_or_self(&rel, dir)),
            None => false,
        }
    });
    let files = builder
        .build()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_some_and(|t| t.is_file()))
        .filter_map(|entry| crate::paths::to_workspace_relative(root, entry.path()))
        .collect();
    Ok(files)
}

/// Whether a single (workspace-relative) path is inside an always-excluded
/// directory — used by the watcher to drop self-triggered events cheaply.
/// Runs on the watcher hot path, so it allocates nothing: it strips the `dir`
/// prefix and checks the segment boundary rather than building a `"{dir}/"`.
pub fn is_always_excluded(workspace_relative: &str) -> bool {
    let normalized = crate::paths::normalize_slashes(workspace_relative);
    ALWAYS_EXCLUDED
        .iter()
        .any(|dir| match normalized.strip_prefix(dir) {
            Some(rest) => rest.is_empty() || rest.starts_with('/'),
            None => false,
        })
}

/// A cheap event filter for the watcher hot path: drops paths the workspace
/// walk would ignore, so gitignored build churn (`target/`, `node_modules/`)
/// never dirties the index. Covers the root `.gitignore`/`.ignore`, the
/// `config.ignore` globs, the always-excluded dirs, **and every nested
/// per-directory `.gitignore`/`.ignore` in the workspace**.
///
/// The nested half is not a refinement, it is the difference between a filter
/// that works and one that does not. This filter and the walker must agree,
/// because every path the filter admits and the walker then rejects is pure
/// waste: `apply_changes` re-walks the path's parent directory looking for a new
/// member, and the semantic tier reads and hashes the file to decide it has no
/// chunks. Neither can ever index it. Consulting only the root `.gitignore`
/// meant a rule one level down — `packages/native/app/.gitignore` holding
/// `target/`, the single most common shape in a monorepo — was invisible here,
/// so an ordinary `cargo build` fed tens of thousands of artifact writes into
/// that loop. Observed: two servers pinned ~7 cores for hours and grew to 700 MB
/// against a workspace whose *index* is 926 files.
///
/// **Built once, in `WorkspaceWatcher::start`, and never rebuilt** — not by
/// `sync {full: true}`, which re-walks the engine's membership and leaves this
/// matcher alone. So an ignore-rule edit changes what the *index* holds without
/// changing what this filter admits, until the process restarts.
///
/// The two halves of that differ. An edited `.gitignore` still reaches the
/// engine, because `is_ignore_control_file` forwards its event unconditionally,
/// and the resulting membership resync applies the new rule. An edited
/// `.git/info/exclude` does not: `.git/` is always excluded, so no event is ever
/// forwarded for it, and only a restart picks the change up. Both leave this
/// filter stale in the meantime, which costs a wasted re-walk per event on a
/// newly-ignored path and never wrong results. Tracked separately rather than
/// fixed here, because making it live means either watching inside `.git/` or
/// rebuilding the watcher mid-flight.
pub struct WatcherIgnore {
    /// The root `.gitignore`/`.ignore` only.
    gitignore: Gitignore,
    /// `config.ignore` plus the always-excluded dirs — the walker's `Override`
    /// layer, which outranks every ignore file at every depth.
    overrides: Gitignore,
    /// One matcher per directory holding a `.gitignore`/`.ignore`, paired with
    /// that directory's workspace-relative path. Ordered **deepest first**, so
    /// the nearest rule decides — git's own precedence, and what makes a nested
    /// `!negation` able to re-include something a shallower rule excluded.
    nested: Vec<(String, Gitignore)>,
    /// Mirrors the walker's `hidden` policy so the watcher never offers a path
    /// the walk would drop (which would otherwise cost a wasted re-walk).
    index_hidden: bool,
}

impl WatcherIgnore {
    pub fn build(root: &Path, config: &ScoutConfig) -> WatcherIgnore {
        // The same resolved answer the walker uses, applied to all three
        // matchers below. `GitignoreBuilder::case_insensitive` affects **only
        // globs added after it** (its own doc), so every `case_insensitive` call
        // here precedes the `add` calls it governs; setting it afterwards
        // compiles case-sensitive globs and silently reinstates the bug.
        let fold_case = config.folds_gitignore_case();

        let mut builder = GitignoreBuilder::new(root);
        let _ = builder.case_insensitive(fold_case);

        // **Lowest precedence first.** Within one `Gitignore` the last matching
        // glob decides, so add order *is* precedence order, and git ranks these
        // the other way round from the order they are written here:
        // `.git/info/exclude` is the weakest, a per-directory `.gitignore` beats
        // it, and rg puts `.ignore` above both. Adding the exclude file last
        // inverted that, so a root `!keep.txt` re-include lost to an
        // `info/exclude` rule the walker had already overruled — and the watcher
        // then dropped edits to a file the walker indexes.
        //
        // The walker runs with `git_exclude(true)`, so `.git/info/exclude` is
        // part of its answer and has to be part of this one. Scout writes
        // `.glider/` into that very file, so every scout workspace has one.
        //
        // **Only when `root` is itself the repository root.** These patterns are
        // anchored at the repository, and this matcher anchors at `root`; where
        // the two differ, a rooted rule would match the wrong subtree. Getting
        // that wrong is not symmetric — admitting too much only wastes a re-walk,
        // while dropping an event means an edit never reaches the index at all.
        // So the safe direction is the default, and the fix applies where the
        // anchors provably agree.
        //
        // Global excludes (`core.excludesFile`) stay out for the same reason
        // plus a second: finding them means reading the user's global config,
        // which this crate deliberately does not do. They remain an
        // over-admission — wasteful, never wrong.
        if root.join(".git").exists()
            && let Ok(Some(git_dir)) = crate::git_config::resolve_git_dir(root)
            && let Ok(common_dir) = crate::git_config::resolve_common_dir(&git_dir)
        {
            let _ = builder.add(common_dir.join("info").join("exclude"));
        }
        let _ = builder.add(root.join(".gitignore"));
        let _ = builder.add(root.join(".ignore"));

        // `config.ignore` and the always-excluded dirs are a *separate*, higher
        // precedence layer, not more gitignore rules. `configure_builder` gives
        // them to the walker as an `Override`, which wins over every ignore file,
        // so folding them in here would let a nested `!negation` re-admit a path
        // the walker still excludes — and the whole point of this filter is that
        // the two agree.
        let mut overrides = GitignoreBuilder::new(root);
        let _ = overrides.case_insensitive(fold_case);
        for glob in &config.ignore {
            let _ = overrides.add_line(None, glob);
        }
        for dir in ALWAYS_EXCLUDED {
            let _ = overrides.add_line(None, &format!("{dir}/"));
        }

        // Collect nested ignore files with a walker that always shows hidden
        // entries. The index walker is configured `hidden(!index_hidden)`, and a
        // `.gitignore` *is* a dotfile — so under `index-hidden = false` the very
        // files this needs would be invisible, leaving `nested` empty and handing
        // back the build-artifact event storm this exists to prevent. Ignore rules
        // themselves are never results, so showing them here changes no output.
        // Everything else is the index walker's configuration, so discovery still
        // obeys the rules it is discovering and cannot descend into `target/`.
        let mut discovery = config.clone();
        discovery.index_hidden = true;
        let mut nested: Vec<(String, Gitignore)> = Vec::new();
        if let Ok(walker) = workspace_walker(root, &discovery) {
            for entry in walker.flatten() {
                if !entry.file_type().is_some_and(|t| t.is_file()) {
                    continue;
                }
                let name = entry.file_name().to_string_lossy();
                if name != ".gitignore" && name != ".ignore" {
                    continue;
                }
                let Some(parent) = entry.path().parent() else {
                    continue;
                };
                // The root's own files are already in `gitignore` above.
                if parent == root {
                    continue;
                }
                let Some(dir_rel) = crate::paths::to_workspace_relative(root, parent) else {
                    continue;
                };
                // Not `Gitignore::new`: the convenience constructor offers no
                // case option, and a nested rule left case-sensitive under a
                // folding walker is exactly the disagreement this type exists to
                // prevent. `GitignoreBuilder::new(parent)` reproduces what
                // `Gitignore::new` does with the root it infers.
                let mut nested_builder = GitignoreBuilder::new(parent);
                let _ = nested_builder.case_insensitive(fold_case);
                let _ = nested_builder.add(entry.path());
                let gi = nested_builder
                    .build()
                    .unwrap_or_else(|_| Gitignore::empty());
                nested.push((dir_rel, gi));
            }
        }
        // Deepest first. Longer path ⇒ deeper, since all are under the same root.
        nested.sort_by_key(|n| std::cmp::Reverse(n.0.len()));

        WatcherIgnore {
            gitignore: builder.build().unwrap_or_else(|_| Gitignore::empty()),
            overrides: overrides.build().unwrap_or_else(|_| Gitignore::empty()),
            nested,
            index_hidden: config.index_hidden,
        }
    }

    /// Whether any ignore rule excludes `rel`, in the walker's precedence order:
    /// configured overrides first and final, then the nearest ignore file, then
    /// the root's.
    fn is_ignored(&self, rel: &str) -> bool {
        // Highest precedence and not overridable — the walker applies these as an
        // `Override`, so no ignore file at any depth can re-admit the path.
        if self
            .overrides
            .matched_path_or_any_parents(rel, false)
            .is_ignore()
        {
            return true;
        }
        for (dir, gi) in &self.nested {
            let Some(under) = rel
                .strip_prefix(dir.as_str())
                .and_then(|r| r.strip_prefix('/'))
            else {
                continue;
            };
            // `is_dir: false` is the safe default — a directory delete looks the
            // same as a file's, and children are caught by the parent check.
            match gi.matched_path_or_any_parents(under, false) {
                ignore::Match::Ignore(_) => return true,
                // An explicit `!` re-include at this depth beats anything
                // shallower, so stop rather than keep looking outward.
                ignore::Match::Whitelist(_) => return false,
                ignore::Match::None => {}
            }
        }
        self.gitignore
            .matched_path_or_any_parents(rel, false)
            .is_ignore()
    }

    /// Absolute event path → workspace-relative, `None` when outside the
    /// root, always-excluded, hidden (when hidden indexing is off), or ignored
    /// by the workspace's rules.
    pub fn to_indexable_relative(&self, root: &Path, absolute: &Path) -> Option<String> {
        let rel = crate::paths::to_workspace_relative(root, absolute)?;
        if is_always_excluded(&rel) {
            return None;
        }
        // `.gitignore`/`.ignore` events always reach the engine (they re-scope
        // their subtree), bypassing both the hidden filter and the ignore
        // matcher — a `.gitignore` can match itself (e.g. a `*` rule), and
        // dropping its own event would leave an edited rule unapplied. They are
        // never indexed as results either way; this only forwards the event.
        // (`.git`/`.glider` were already excluded above.)
        if is_ignore_control_file(&rel) {
            return Some(rel);
        }
        // When hidden indexing is off, drop any path with a dot-segment to
        // match the walker's `hidden(true)`. Always-excluded `.git`/`.glider`
        // were handled above; this covers the rest (`.github/`, `.eslintrc`).
        if !self.index_hidden && rel.split('/').any(|seg| seg.starts_with('.')) {
            return None;
        }
        // `matched_path_or_any_parents` catches a file under an ignored dir
        // (e.g. `target/x` because `target/` is ignored). is_dir is unknown
        // for a delete; false is the safe default (a directory delete still
        // has its children filtered by the parent-dir check).
        if self.is_ignored(&rel) {
            return None;
        }
        Some(rel)
    }
}

/// Always-excluded-only filter (no gitignore matcher), for callers that only
/// need the `.git`/`.glider` guard.
pub fn to_indexable_relative(root: &Path, absolute: &Path) -> Option<String> {
    let rel = crate::paths::to_workspace_relative(root, absolute)?;
    if is_always_excluded(&rel) {
        None
    } else {
        Some(rel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn write(root: &Path, rel: &str, content: &str) {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    #[test]
    fn nested_gitignore_matches_ripgrep_semantics() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, ".gitignore", "*.log\n/build/\n");
        write(root, "src/.gitignore", "generated.rs\n");
        write(root, "src/main.rs", "fn main() {}");
        write(root, "src/generated.rs", "// generated");
        write(root, "src/debug.log", "log");
        write(root, "build/out.txt", "artifact");
        write(root, "docs/notes.md", "notes");

        let files = workspace_files(root, &ScoutConfig::default()).unwrap();
        assert!(files.contains(&"src/main.rs".to_string()));
        assert!(files.contains(&"docs/notes.md".to_string()));
        assert!(
            !files.contains(&"src/generated.rs".to_string()),
            "nested .gitignore applies"
        );
        assert!(
            !files.contains(&"src/debug.log".to_string()),
            "root .gitignore applies below"
        );
        assert!(
            !files.iter().any(|f| f.starts_with("build/")),
            "ignored dir is not entered"
        );
    }

    #[test]
    fn glider_dir_always_excluded() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "src/main.rs", "fn main() {}");
        write(root, ".glider/scout/index/data.bin", "state");
        write(root, ".git/config", "[core]");
        // A non-gitignored hidden file users expect to search.
        write(root, ".github/workflows/ci.yml", "on: push");

        let files = workspace_files(root, &ScoutConfig::default()).unwrap();
        assert!(files.contains(&"src/main.rs".to_string()));
        assert!(
            files.contains(&".github/workflows/ci.yml".to_string()),
            "hidden non-gitignored files are indexed by default: {files:?}"
        );
        assert!(
            !files.iter().any(|f| f.contains(".glider")),
            "scout's own state must never be indexed: {files:?}"
        );
        assert!(
            !files.iter().any(|f| f.starts_with(".git/")),
            ".git/ stays excluded even with hidden indexing on: {files:?}"
        );
        assert!(is_always_excluded(".glider/scout/index/data.bin"));
        assert!(is_always_excluded(".git/info/exclude"));
        assert!(!is_always_excluded("src/main.rs"));
    }

    /// A sibling product's runtime state is the same class of self-exclusion as
    /// scout's own, and it is not gitignored in every workspace that has one.
    ///
    /// `.glider-trace` needs its own entry: the guard strips an entry as a path
    /// prefix and requires the remainder to start with `/`, so `.glider` does
    /// not cover `.glider-trace` (the remainder is `-trace/...`). Issue #272
    /// found scout walking and indexing GliderTrace's session directory.
    #[test]
    fn glider_trace_state_is_excluded_too() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "src/main.rs", "fn main() {}");
        write(root, ".glider-trace/sessions/run-1/stdout.log", "output");

        let files = workspace_files(root, &ScoutConfig::default()).unwrap();
        assert!(files.contains(&"src/main.rs".to_string()));
        assert!(
            !files.iter().any(|f| f.starts_with(".glider-trace/")),
            "a sibling product's runtime state must not be indexed: {files:?}"
        );
        assert!(is_always_excluded(
            ".glider-trace/sessions/run-1/stdout.log"
        ));

        // A real source directory that merely starts with the same letters is
        // still indexed - the guard matches whole path segments, not prefixes.
        write(root, ".glider-tracing-docs/notes.md", "docs");
        let files = workspace_files(root, &ScoutConfig::default()).unwrap();
        assert!(
            files.contains(&".glider-tracing-docs/notes.md".to_string()),
            "only the exact state directories are excluded: {files:?}"
        );
    }

    #[test]
    fn index_hidden_false_restores_rg_default() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "src/main.rs", "fn main() {}");
        write(root, ".github/workflows/ci.yml", "on: push");
        write(root, ".env.example", "KEY=");

        let config = ScoutConfig {
            index_hidden: false,
            ..Default::default()
        };
        let files = workspace_files(root, &config).unwrap();
        assert!(files.contains(&"src/main.rs".to_string()));
        assert!(
            !files.iter().any(|f| f.starts_with('.')),
            "index-hidden=false skips all dotfiles/dot-dirs like plain rg: {files:?}"
        );
    }

    #[test]
    fn hidden_gitignored_dotfiles_still_excluded() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, ".gitignore", ".env\n.cache/\n");
        write(root, ".github/workflows/ci.yml", "on: push");
        write(root, ".env", "SECRET=1");
        write(root, ".cache/blob", "x");

        // Default (hidden indexed) still honors .gitignore for dot-junk.
        let files = workspace_files(root, &ScoutConfig::default()).unwrap();
        assert!(files.contains(&".github/workflows/ci.yml".to_string()));
        assert!(
            !files.contains(&".env".to_string()),
            "gitignored .env dropped"
        );
        assert!(
            !files.iter().any(|f| f.starts_with(".cache/")),
            "gitignored .cache/ dropped"
        );
    }

    /// Issue #287, reduced to its shape: the rule is lowercase, the directory
    /// on disk is capitalized, and git — with `core.ignorecase = true`, which it
    /// writes itself on every Windows clone — ignores the tree anyway.
    ///
    /// The fixture creates only the capitalized directory. A fixture with both
    /// `packages/` and `Packages/` could not exist on the filesystems this bug
    /// occurs on, and asserting against a tree the platform cannot hold is how a
    /// test passes everywhere and protects nothing.
    #[test]
    fn a_lowercase_rule_excludes_a_capitalized_tree_when_git_folds_case() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // Both real lines from the reporting repository's .gitignore.
        write(root, ".gitignore", "**/packages/*\n/Initech/packages\n");
        write(root, "Initech/Src/Program.cs", "class Program {}");
        write(
            root,
            "Initech/Packages/AWSSDK.SSM.3.7.102.6/lib/net45/AWSSDK.SSM.xml",
            "<doc><assembly>…</assembly></doc>",
        );

        let folded = workspace_files(
            root,
            &ScoutConfig::default().with_gitignore_case_folding(true),
        )
        .unwrap();
        assert!(
            folded.contains(&"Initech/Src/Program.cs".to_string()),
            "real source is untouched: {folded:?}"
        );
        assert!(
            !folded.iter().any(|f| f.contains("Packages/")),
            "git ignores this tree, so scout must not index it in any tier: {folded:?}"
        );

        // And a case-sensitive repository still gets case-sensitive matching —
        // the fix is scoped to workspaces whose git says otherwise.
        let exact = workspace_files(
            root,
            &ScoutConfig::default().with_gitignore_case_folding(false),
        )
        .unwrap();
        assert!(
            exact.iter().any(|f| f.contains("AWSSDK.SSM.xml")),
            "without folding the capitalized tree is in scope, as rg would have it: {exact:?}"
        );
    }

    /// The watcher's matchers must fold too. If they do not, every write under
    /// the ignored tree is admitted, re-walks its parent directory, and is read
    /// and hashed by the semantic tier — for a file the walker can never index.
    #[test]
    fn the_watcher_folds_case_wherever_the_walker_does() {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        write(&root, ".gitignore", "packages/\n");
        // A nested rule as well: nested matchers are built through a different
        // constructor, and `Gitignore::new` cannot fold at all.
        write(&root, "web/.gitignore", "node_modules/\n");

        let matcher = WatcherIgnore::build(
            &root,
            &ScoutConfig::default().with_gitignore_case_folding(true),
        );
        assert_eq!(
            matcher.to_indexable_relative(&root, &root.join("Packages/Pkg.1.0.0/lib/doc.xml")),
            None,
            "root rule, folded"
        );
        assert_eq!(
            matcher.to_indexable_relative(&root, &root.join("web/Node_Modules/pkg/index.js")),
            None,
            "nested rule, folded — this is the `Gitignore::new` trap"
        );
        // Nothing here creates the lowercase spelling of either directory, so
        // the mismatch survives a case-insensitive filesystem. (`WatcherIgnore`
        // matches on the string, so these paths need not exist at all.)
        assert_eq!(
            matcher
                .to_indexable_relative(&root, &root.join("web/src/app.ts"))
                .as_deref(),
            Some("web/src/app.ts"),
            "ordinary source beside the folded rules is still watched"
        );
    }

    /// A configured `ignore` glob is scout's own layer, not git's, but it lands
    /// in the same two places (the walker's `Override`, the watcher's override
    /// matcher) and must fold identically in both or they disagree.
    #[test]
    fn configured_ignore_globs_fold_with_everything_else() {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        write(&root, "Generated/Api.cs", "class Api {}");
        let config = ScoutConfig {
            ignore: vec!["generated/".into()],
            ..Default::default()
        }
        .with_gitignore_case_folding(true);

        let files = workspace_files(&root, &config).unwrap();
        assert!(
            !files.iter().any(|f| f.starts_with("Generated/")),
            "the walker's Override folds: {files:?}"
        );
        assert_eq!(
            WatcherIgnore::build(&root, &config)
                .to_indexable_relative(&root, &root.join("Generated/Api.cs")),
            None,
            "and the watcher's override matcher folds the same way"
        );
    }

    /// End to end from a real repository layout: a `.git/config` carrying
    /// `core.ignorecase = true` is what `auto` reads, with no explicit knob.
    #[test]
    fn detection_from_the_repositorys_own_git_config_drives_the_walk() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, ".git/config", "[core]\n\tignorecase = true\n");
        write(root, ".gitignore", "packages/\n");
        write(root, "Packages/Dep.2.0.0/lib/net45/Dep.xml", "<doc/>");
        write(root, "src/main.rs", "fn main() {}");

        let mut config = ScoutConfig::default();
        assert!(
            !config.folds_gitignore_case(),
            "nothing is folded before detection runs"
        );
        config.resolve_gitignore_case(root);
        assert!(config.folds_gitignore_case(), "auto reads core.ignorecase");

        let files = workspace_files(root, &config).unwrap();
        assert!(files.contains(&"src/main.rs".to_string()));
        assert!(
            !files.iter().any(|f| f.starts_with("Packages/")),
            "{files:?}"
        );
    }

    /// `.git/info/exclude` is part of the walker's answer (`git_exclude(true)`),
    /// so it has to be part of the watcher's. Scout writes `.glider/` into that
    /// file itself, so every scout workspace has one.
    #[test]
    fn the_watcher_honors_the_repositorys_exclude_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        write(&root, ".git/info/exclude", "scratch/\n");
        write(&root, "scratch/notes.txt", "local only");
        write(&root, "src/main.rs", "fn main() {}");

        let config = ScoutConfig::default();
        let files = workspace_files(&root, &config).unwrap();
        assert!(
            !files.iter().any(|f| f.starts_with("scratch/")),
            "the walker already excluded it: {files:?}"
        );
        assert_eq!(
            WatcherIgnore::build(&root, &config)
                .to_indexable_relative(&root, &root.join("scratch/notes.txt")),
            None,
            "and the watcher must agree, or every write there costs a re-walk \
             and a semantic read for a file that can never be indexed"
        );
    }

    /// Git ranks `.git/info/exclude` **below** a per-directory `.gitignore`, so
    /// a root `!keep.txt` re-includes a file the exclude file dropped.
    ///
    /// Inside one `Gitignore` the last matching glob decides, so add order is
    /// precedence order. Adding the exclude file last inverted git's ranking and
    /// made the watcher drop edits to a file the walker indexes — the one
    /// direction of disagreement that loses work rather than merely wasting it.
    #[test]
    fn a_root_gitignore_negation_beats_the_exclude_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        write(&root, ".git/info/exclude", "keep.txt\ndrop.txt\n");
        write(&root, ".gitignore", "!keep.txt\n");
        write(&root, "keep.txt", "re-included by the root .gitignore");
        write(&root, "drop.txt", "excluded, nothing re-includes it");

        let config = ScoutConfig::default();
        let files = workspace_files(&root, &config).unwrap();
        assert!(
            files.contains(&"keep.txt".to_string()),
            "the walker honors git's precedence: {files:?}"
        );
        assert!(!files.contains(&"drop.txt".to_string()), "{files:?}");

        let matcher = WatcherIgnore::build(&root, &config);
        assert_eq!(
            matcher
                .to_indexable_relative(&root, &root.join("keep.txt"))
                .as_deref(),
            Some("keep.txt"),
            "and the watcher must too, or edits to an indexed file are dropped"
        );
        assert_eq!(
            matcher.to_indexable_relative(&root, &root.join("drop.txt")),
            None,
            "while a rule nothing overrules still applies"
        );
    }

    /// The knob overrules detection in both directions — a case-insensitive
    /// mount under Linux, or a repository whose recorded value is stale.
    #[test]
    fn the_explicit_knob_beats_detection() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, ".git/config", "[core]\n\tignorecase = true\n");

        let mut config = ScoutConfig::default();
        config.resolve_gitignore_case(root);
        assert!(config.folds_gitignore_case());

        config.gitignore_case_insensitive = Some(false);
        assert!(!config.folds_gitignore_case(), "the user's `false` wins");

        // And the reverse: a knob set without any detection having run.
        let forced = ScoutConfig::default().with_gitignore_case_folding(true);
        assert!(
            forced.folds_gitignore_case(),
            "an explicit setting never depends on detection having been called"
        );
    }

    #[test]
    fn config_ignore_globs_apply() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "a.generated.ts", "x");
        write(root, "a.ts", "x");

        let config = ScoutConfig {
            ignore: vec!["*.generated.*".into()],
            ..Default::default()
        };
        let files = workspace_files(root, &config).unwrap();
        assert!(files.contains(&"a.ts".to_string()));
        assert!(!files.contains(&"a.generated.ts".to_string()));
    }

    #[test]
    fn watcher_ignore_drops_gitignored_churn() {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        write(&root, ".gitignore", "target/\n*.log\n");
        let config = ScoutConfig {
            ignore: vec!["*.generated.*".into()],
            ..Default::default()
        };
        let matcher = WatcherIgnore::build(&root, &config);

        // Real source change → offered.
        assert_eq!(
            matcher
                .to_indexable_relative(&root, &root.join("src").join("main.rs"))
                .as_deref(),
            Some("src/main.rs")
        );
        // Gitignored build churn → dropped (this is the flooding fix).
        assert_eq!(
            matcher.to_indexable_relative(&root, &root.join("target").join("x.rs")),
            None
        );
        assert_eq!(
            matcher.to_indexable_relative(&root, &root.join("build.log")),
            None
        );
        // config.ignore glob → dropped.
        assert_eq!(
            matcher.to_indexable_relative(&root, &root.join("a.generated.ts")),
            None
        );
        // Always-excluded → dropped.
        assert_eq!(
            matcher.to_indexable_relative(&root, &root.join(".glider").join("scout").join("f")),
            None
        );
        // Outside the root → dropped.
        assert_eq!(
            matcher.to_indexable_relative(&root, Path::new("/elsewhere/x.rs")),
            None
        );
    }

    #[test]
    fn watcher_hidden_policy_mirrors_the_walker() {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        let ci = root.join(".github").join("workflows").join("ci.yml");

        // Default (hidden indexed): a hidden non-gitignored path is offered.
        let default_matcher = WatcherIgnore::build(&root, &ScoutConfig::default());
        assert_eq!(
            default_matcher.to_indexable_relative(&root, &ci).as_deref(),
            Some(".github/workflows/ci.yml")
        );

        // index-hidden=false: the watcher drops it to match hidden(true), but
        // .git/.glider stay dropped regardless.
        let strict = WatcherIgnore::build(
            &root,
            &ScoutConfig {
                index_hidden: false,
                ..Default::default()
            },
        );
        assert_eq!(strict.to_indexable_relative(&root, &ci), None);
        assert_eq!(
            strict
                .to_indexable_relative(&root, &root.join("src").join("main.rs"))
                .as_deref(),
            Some("src/main.rs")
        );
    }

    #[test]
    fn watcher_forwards_ignore_control_events_even_when_hidden_off() {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        let strict = WatcherIgnore::build(
            &root,
            &ScoutConfig {
                index_hidden: false,
                ..Default::default()
            },
        );

        // .gitignore/.ignore edits must reach the engine so an added/removed
        // rule re-scopes its subtree — even though hidden files are dropped.
        assert_eq!(
            strict
                .to_indexable_relative(&root, &root.join("src").join(".gitignore"))
                .as_deref(),
            Some("src/.gitignore")
        );
        assert_eq!(
            strict
                .to_indexable_relative(&root, &root.join(".ignore"))
                .as_deref(),
            Some(".ignore")
        );
        // Other hidden paths stay dropped.
        assert_eq!(
            strict.to_indexable_relative(&root, &root.join(".github").join("ci.yml")),
            None
        );
    }

    #[test]
    fn watcher_forwards_ignore_control_events_even_when_the_rules_match_them() {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        // A `.gitignore` that ignores everything, including itself.
        std::fs::write(root.join(".gitignore"), "*\n").unwrap();
        let matcher = WatcherIgnore::build(&root, &ScoutConfig::default());

        // The control file's own event must still be forwarded so an edit
        // re-scopes, even though the matcher would otherwise ignore it.
        assert_eq!(
            matcher
                .to_indexable_relative(&root, &root.join(".gitignore"))
                .as_deref(),
            Some(".gitignore")
        );
        // A regular source file is still dropped by the `*` rule.
        assert_eq!(
            matcher.to_indexable_relative(&root, &root.join("src").join("main.rs")),
            None
        );
    }

    #[test]
    fn watcher_event_filtering() {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        assert_eq!(
            to_indexable_relative(&root, &root.join("src").join("x.rs")).as_deref(),
            Some("src/x.rs")
        );
        assert_eq!(
            to_indexable_relative(&root, &root.join(".glider").join("scout").join("f")),
            None
        );
        assert_eq!(
            to_indexable_relative(&root, Path::new("/somewhere/else")),
            None
        );
    }
}

/// The watcher filter and the walker must agree about what is in scope. Every
/// path the filter admits but the walker rejects costs a parent-directory
/// re-walk plus a semantic read+hash, for a file that can never be indexed.
#[cfg(test)]
mod filter_agrees_with_walker {
    use super::*;
    use std::fs;

    /// Build a monorepo whose ignore rule lives one level down — the shape that
    /// caused the incident, and the most common shape there is.
    fn nested_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::create_dir_all(root.join("packages/native/app/src")).unwrap();
        fs::write(root.join("packages/native/app/.gitignore"), "target/\n").unwrap();
        fs::write(root.join("packages/native/app/src/main.rs"), "fn main(){}").unwrap();
        fs::create_dir_all(root.join("packages/native/app/target/debug")).unwrap();
        fs::write(root.join("packages/native/app/target/debug/big.rlib"), "x").unwrap();
        dir
    }

    #[test]
    fn a_nested_gitignore_excludes_build_artifacts_from_the_watcher_too() {
        let dir = nested_repo();
        let root = dir.path();
        let matcher = WatcherIgnore::build(root, &ScoutConfig::default());

        assert_eq!(
            matcher.to_indexable_relative(
                root,
                &root.join("packages/native/app/target/debug/big.rlib")
            ),
            None,
            "a nested .gitignore must exclude build output from the watcher, not \
             just from the walk — admitting it costs a re-walk and a read per file"
        );
        assert_eq!(
            matcher
                .to_indexable_relative(root, &root.join("packages/native/app/src/main.rs"))
                .as_deref(),
            Some("packages/native/app/src/main.rs"),
            "ordinary source beside the ignored directory is still watched"
        );
    }

    #[test]
    fn the_filter_admits_exactly_what_the_walker_indexes() {
        // The invariant behind the fix, stated directly over the whole tree.
        let dir = nested_repo();
        let root = dir.path();
        let config = ScoutConfig::default();
        let matcher = WatcherIgnore::build(root, &config);
        let indexed: std::collections::HashSet<String> = workspace_files(root, &config)
            .unwrap()
            .into_iter()
            .collect();

        for rel in [
            "packages/native/app/src/main.rs",
            "packages/native/app/target/debug/big.rlib",
        ] {
            let admitted = matcher
                .to_indexable_relative(root, &root.join(rel))
                .is_some();
            // `.gitignore` files themselves are deliberately forwarded even
            // though they are never indexed (they re-scope their subtree).
            assert_eq!(
                admitted,
                indexed.contains(rel),
                "{rel}: watcher admitted={admitted}, walker indexed={}",
                indexed.contains(rel)
            );
        }
    }

    #[test]
    fn nested_rules_still_apply_when_hidden_indexing_is_off() {
        // `index-hidden = false` makes the index walker skip dotfiles — and a
        // `.gitignore` is a dotfile. Discovering nested rules through that walker
        // would find none, silently restoring the event storm for a supported
        // configuration.
        let dir = nested_repo();
        let root = dir.path();
        let config = ScoutConfig {
            index_hidden: false,
            ..ScoutConfig::default()
        };
        let matcher = WatcherIgnore::build(root, &config);
        assert_eq!(
            matcher.to_indexable_relative(
                root,
                &root.join("packages/native/app/target/debug/big.rlib")
            ),
            None,
            "the nested rule must be found even when the walker hides dotfiles"
        );
    }

    #[test]
    fn a_configured_ignore_outranks_a_nested_negation() {
        // `config.ignore` reaches the walker as an `Override`, which beats every
        // ignore file. A nested `!` must not re-admit what configuration excluded,
        // or the filter would forward churn the walker still drops.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::create_dir_all(root.join("pkg")).unwrap();
        fs::write(root.join("pkg/.gitignore"), "!a.generated.ts\n").unwrap();
        fs::write(root.join("pkg/a.generated.ts"), "x").unwrap();
        let config = ScoutConfig {
            ignore: vec!["*.generated.*".into()],
            ..ScoutConfig::default()
        };

        let matcher = WatcherIgnore::build(root, &config);
        let indexed = workspace_files(root, &config).unwrap();

        assert!(
            matcher
                .to_indexable_relative(root, &root.join("pkg/a.generated.ts"))
                .is_none(),
            "a configured ignore is not overridable by a nested negation"
        );
        assert!(
            !indexed.iter().any(|p| p.contains("a.generated.ts")),
            "and the walker agrees, which is the invariant"
        );
    }

    /// A workspace carrying the shapes that actually break things, at scale.
    ///
    /// Fixture policy:
    /// a fixture made only of well-formed source tests only the happy path. The
    /// runaway this module guards against needed a **nested** ignore file and a
    /// populated ignored tree beneath it — neither of which the hand-written
    /// fixtures had, which is exactly why every test passed while two servers
    /// burned seven cores.
    fn generated_workspace(files_per_dir: usize) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let write = |rel: &str, body: &str| {
            let p = root.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, body).unwrap();
        };
        fs::create_dir_all(root.join(".git")).unwrap();
        write(".gitignore", "*.log\ndist/\npackages/\n");
        // The repository exclude file the walker reads via `git_exclude(true)`,
        // with a populated tree beneath it. Without both, the fixture cannot
        // tell a watcher that honors that file from one that ignores it.
        write(".git/info/exclude", "scratch/\n");
        write("scratch/local-notes.md", "excluded by .git/info/exclude\n");

        // Nested ignore files at two depths, each with a populated ignored tree —
        // the monorepo shape, and the one that hid the defect.
        write("pkg/rust/.gitignore", "target/\n");
        write(
            "pkg/web/.gitignore",
            "node_modules/\ncoverage/\n!keep.log\n",
        );

        for i in 0..files_per_dir {
            write(&format!("pkg/rust/src/m{i}.rs"), "pub fn f() {}\n");
            write(
                &format!("pkg/web/src/m{i}.ts"),
                "export const f = () => {};\n",
            );
            // Ignored by the nested rules — must never be offered.
            write(&format!("pkg/rust/target/debug/a{i}.rlib"), "binary-ish\n");
            write(
                &format!("pkg/web/node_modules/dep/i{i}.js"),
                "module.exports={};\n",
            );
            // Ignored by the root rule.
            write(&format!("logs/run{i}.log"), "noise\n");
            write(&format!("dist/bundle{i}.js"), "minified\n");
        }
        // A rule whose case does not match the directory on disk, at both
        // depths. Git folds these on Windows and on a case-insensitive macOS
        // volume, so under a folding config they are ignored and under a
        // case-sensitive one they are ordinary members — and the walker and the
        // filter have to make the *same* choice either way.
        // Neither name may differ only in case from one written above: on a
        // case-insensitive filesystem the two `create_dir_all` calls resolve to
        // one directory, the mismatch vanishes, and the fixture quietly stops
        // testing folding on the very platforms folding exists for. So the
        // nested case is `Coverage/` against a `coverage/` rule, not
        // `Node_Modules/` against the `node_modules/` tree the loop populates.
        write("Packages/Dep.1.2.3/lib/net45/Dep.xml", "<doc/>\n");
        write("pkg/web/Coverage/lcov-report/index.html", "<html/>\n");

        // The shapes a semantic/structural fixture also needs present.
        write("pnpm-lock.yaml", "lockfileVersion: '9.0'\npackages:\n");
        write("vendor/dep/lib.go", "package dep\n");
        write("pkg/web/keep.log", "re-included by the nested negation\n");
        write("no-newline.txt", "trailing newline absent");
        fs::write(root.join("blob.bin"), b"\x00\x01\x02needle\x00").unwrap();
        dir
    }

    #[test]
    fn the_filter_and_the_walker_agree_over_a_whole_generated_workspace() {
        // The invariant, stated over every path rather than a hand-picked few.
        // An invariant test is the cheapest genre and the one that would have
        // caught the runaway: both components were individually correct, and it
        // was their *disagreement* that cost seven cores for hours.
        let dir = generated_workspace(40);
        let root = dunce::canonicalize(dir.path()).unwrap();

        for config in [
            ScoutConfig::default(),
            ScoutConfig {
                index_hidden: false,
                ..ScoutConfig::default()
            },
            ScoutConfig {
                ignore: vec!["*.generated.*".into(), "vendor/".into()],
                ..ScoutConfig::default()
            },
            // Case folding on, alone and combined with a configured glob. The
            // fold reaches five separate matchers (the walker's ignore files and
            // its Override; the watcher's root, nested, and override matchers),
            // and `GitignoreBuilder::case_insensitive` governs only the globs
            // added *after* it — so a single missed call, or one made in the
            // wrong order, shows up here as a disagreement rather than as
            // silent per-file waste in production.
            ScoutConfig::default().with_gitignore_case_folding(true),
            ScoutConfig {
                ignore: vec!["*.generated.*".into(), "Vendor/".into()],
                ..ScoutConfig::default()
            }
            .with_gitignore_case_folding(true),
        ] {
            let matcher = WatcherIgnore::build(&root, &config);
            let indexed: std::collections::HashSet<String> = workspace_files(&root, &config)
                .unwrap()
                .into_iter()
                .collect();

            // Walk the real tree so the comparison covers ignored paths too —
            // enumerating only indexed files would never test the ignored side,
            // which is the side that was wrong.
            let mut checked = 0usize;
            let mut stack = vec![root.clone()];
            while let Some(current) = stack.pop() {
                let Ok(entries) = fs::read_dir(&current) else {
                    continue;
                };
                for entry in entries.flatten() {
                    let path = entry.path();
                    if entry.file_type().is_ok_and(|t| t.is_dir()) {
                        if path.file_name().is_some_and(|n| n == ".git") {
                            continue;
                        }
                        stack.push(path);
                        continue;
                    }
                    let Some(rel) = crate::paths::to_workspace_relative(&root, &path) else {
                        continue;
                    };
                    // Ignore-control files are deliberately forwarded even though
                    // they are never indexed: an edit re-scopes their subtree, so
                    // dropping the event would leave the new rule unapplied.
                    if is_ignore_control_file(&rel) {
                        continue;
                    }
                    let admitted = matcher.to_indexable_relative(&root, &path).is_some();
                    assert_eq!(
                        admitted,
                        indexed.contains(&rel),
                        "{rel}: watcher admitted={admitted}, walker indexed={}",
                        indexed.contains(&rel)
                    );
                    checked += 1;
                }
            }
            assert!(
                checked > 200,
                "the generated workspace must be big enough to be worth walking, got {checked}"
            );
        }
    }

    #[test]
    fn a_deeper_negation_beats_a_shallower_ignore() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(root.join(".gitignore"), "*.log\n").unwrap();
        fs::create_dir_all(root.join("pkg")).unwrap();
        fs::write(root.join("pkg/.gitignore"), "!keep.log\n").unwrap();
        fs::write(root.join("pkg/keep.log"), "x").unwrap();
        fs::write(root.join("drop.log"), "x").unwrap();

        let matcher = WatcherIgnore::build(root, &ScoutConfig::default());
        assert!(
            matcher
                .to_indexable_relative(root, &root.join("pkg/keep.log"))
                .is_some(),
            "the nearest rule wins, so a nested re-include survives a root ignore"
        );
        assert!(
            matcher
                .to_indexable_relative(root, &root.join("drop.log"))
                .is_none(),
            "the root rule still applies where nothing nearer overrides it"
        );
    }
}
