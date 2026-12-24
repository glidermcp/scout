//! Workspace membership, checked against git itself rather than against a
//! fixture of what we believe git does.
//!
//! Issue #287 was scout indexing a whole restored package tree that git ignored,
//! on a repository whose `.gitignore` said `/Initech/packages` while the
//! directory on disk was `Initech/Packages`. It survived the whole suite,
//! because every fixture encoded our own reading of the rules. A user found it
//! by reading the costliest-files table, and suggested the oracle used here:
//! any path scout indexes should be one `git check-ignore` disagrees with.
//!
//! That is what these tests assert, in both case-folding modes — the #287 class
//! of bug appears in only one of them. Where scout deliberately differs from
//! git, the difference is written out as an executable reconciliation rather
//! than left in prose across `ignore_rules.rs` and the architecture spec.
//!
//! Git is a test-only dependency. Scout never shells out to it at runtime (it
//! reads `.git/config` directly, see `git_config`), so these skip cleanly where
//! git is absent rather than failing a build that is otherwise fine.

use scout_core::config::ScoutConfig;
use scout_core::ignore_rules;
use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;

/// Whether a git binary is usable here. CI has one; a minimal container may not.
fn git_available() -> bool {
    Command::new("git")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

fn git(root: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .expect("git runs");
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

/// Every file on disk under `root`, workspace-relative with forward slashes,
/// with no ignore rules applied at all. This is the universe both scout and git
/// are then asked about; `.git` internals are dropped because neither treats
/// them as workspace content.
fn every_file_on_disk(root: &Path) -> BTreeSet<String> {
    ignore::WalkBuilder::new(root)
        .standard_filters(false)
        .hidden(false)
        .build()
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
        .filter_map(|e| scout_core::paths::to_workspace_relative(root, e.path()))
        .filter(|rel| rel != ".git" && !rel.starts_with(".git/"))
        .collect()
}

/// The paths git considers ignored, asked of git itself.
///
/// NUL-delimited in both directions: without `-z`, git quotes any path that is
/// not plain ASCII and escapes the bytes in octal, and a fixture is exactly
/// where such a path belongs.
///
/// Nothing in these fixtures is added to the index on purpose — `check-ignore`
/// does not report a tracked file as ignored, which would quietly empty this
/// set and let every assertion below pass for the wrong reason.
fn git_ignored(root: &Path, candidates: &BTreeSet<String>) -> BTreeSet<String> {
    let mut input = Vec::new();
    for rel in candidates {
        input.extend_from_slice(rel.as_bytes());
        input.push(0);
    }
    let mut child = Command::new("git")
        .current_dir(root)
        .args(["check-ignore", "-z", "--stdin"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("git check-ignore spawns");
    {
        use std::io::Write as _;
        child
            .stdin
            .take()
            .expect("stdin piped")
            .write_all(&input)
            .expect("git accepts the path list");
    }
    let out = child.wait_with_output().expect("git check-ignore finishes");
    // Exit 1 means nothing was ignored, which is a clean answer, not a failure.
    assert!(
        out.status.success() || out.status.code() == Some(1),
        "git check-ignore failed: {out:?}"
    );
    String::from_utf8_lossy(&out.stdout)
        .split('\0')
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

fn config_for(root: &Path) -> ScoutConfig {
    let mut config = ScoutConfig::default();
    config.resolve_gitignore_case(root);
    config
}

fn scout_members(root: &Path, config: &ScoutConfig) -> BTreeSet<String> {
    ignore_rules::workspace_files(root, config)
        .expect("the walk succeeds")
        .into_iter()
        .collect()
}

/// A repository whose ignore rules disagree with the directories on disk in the
/// ways that matter: a case-mismatched rule (#287 itself), a nested
/// `.gitignore`, a negation, a dotfile, and scout's own state directories.
fn fixture(case_insensitive: bool) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let write = |rel: &str, body: &str| {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().expect("has a parent")).expect("mkdir");
        std::fs::write(p, body).expect("write");
    };

    git(root, &["init", "--quiet"]);
    // Written before anything is read, because scout resolves the fold once at
    // startup from this very key.
    git(
        root,
        &[
            "config",
            "core.ignorecase",
            if case_insensitive { "true" } else { "false" },
        ],
    );

    // The #287 shape: the rule is lowercase, the directory is not.
    write(".gitignore", "/vendor/packages\nbuild/\n*.log\n!keep.log\n");
    write("Vendor/Packages/dep.cs", "class Dep {}\n");
    write("vendor/other/kept.cs", "class Kept {}\n");
    write("build/out.cs", "class Out {}\n");
    write("src/main.cs", "class Main {}\n");
    write("src/noisy.log", "noise\n");
    write("src/keep.log", "kept by negation\n");
    // A nested .gitignore re-scopes its own directory.
    write("src/generated/.gitignore", "*.g.cs\n");
    write("src/generated/model.g.cs", "class Model {}\n");
    write("src/generated/hand.cs", "class Hand {}\n");
    // Hidden but not ignored: scout indexes these by default, and so does git.
    write(".github/workflows/ci.yml", "on: push\n");
    // Scout's own state, and its sibling's. Always excluded, whatever git says.
    write(".glider/scout/config.toml", "\n");
    write(".glider-trace/session.json", "{}\n");
    dir
}

/// The oracle: scout's membership is exactly the tree, minus what git ignores,
/// minus scout's own always-excluded directories. Asserted in both fold modes.
#[test]
fn membership_agrees_with_git_check_ignore() {
    if !git_available() {
        eprintln!("skipping: no git binary");
        return;
    }
    for case_insensitive in [false, true] {
        let dir = fixture(case_insensitive);
        let root = dir.path();
        let config = config_for(root);
        assert_eq!(
            config.folds_gitignore_case(),
            case_insensitive,
            "scout must pick up core.ignorecase={case_insensitive} from the repository"
        );

        let on_disk = every_file_on_disk(root);
        let ignored = git_ignored(root, &on_disk);
        let expected: BTreeSet<String> = on_disk
            .iter()
            .filter(|rel| !ignored.contains(*rel))
            // Documented deviation: scout's own state and GliderTrace's are never
            // workspace content, and no `.gitignore` is required to say so.
            .filter(|rel| !ignore_rules::is_always_excluded(rel))
            .cloned()
            .collect();

        let actual = scout_members(root, &config);
        let scout_only: Vec<_> = actual.difference(&expected).collect();
        let git_only: Vec<_> = expected.difference(&actual).collect();
        assert!(
            scout_only.is_empty() && git_only.is_empty(),
            "core.ignorecase={case_insensitive}: scout indexed {scout_only:?} that git ignores, \
             and missed {git_only:?} that git does not"
        );

        // The fixture has to actually exercise the rules, or the equality above
        // is a comparison of two empty differences over a tree nothing ignored.
        assert!(
            !ignored.is_empty(),
            "core.ignorecase={case_insensitive}: fixture ignores nothing, so it proves nothing"
        );
        assert!(
            actual.contains("src/main.cs") && actual.contains(".github/workflows/ci.yml"),
            "the fixture must keep ordinary and hidden-but-unignored files"
        );
    }
}

/// The case-mismatched rule is the whole of #287, so it gets its own assertion
/// rather than being one row inside the equality above. Folding is what decides
/// it, and the two modes must land on opposite answers — a build that folded
/// always, or never, would still satisfy the oracle in one mode alone.
#[test]
fn a_case_mismatched_rule_follows_git_in_both_modes() {
    if !git_available() {
        eprintln!("skipping: no git binary");
        return;
    }
    let mut seen = Vec::new();
    for case_insensitive in [false, true] {
        let dir = fixture(case_insensitive);
        let root = dir.path();
        let config = config_for(root);
        let members = scout_members(root, &config);
        let indexed = members.contains("Vendor/Packages/dep.cs");

        // Whatever scout does, git must agree.
        let ignored = git_ignored(root, &every_file_on_disk(root));
        assert_eq!(
            indexed,
            !ignored.contains("Vendor/Packages/dep.cs"),
            "core.ignorecase={case_insensitive}: scout and git disagree about a \
             case-mismatched ignore rule — this is the #287 failure"
        );
        seen.push(indexed);
    }
    assert_ne!(
        seen[0], seen[1],
        "the fixture must be decided by folding, or it tests only one code path"
    );
}

/// The oracle has to be able to fail, or the two tests above are decoration.
///
/// #287 was scout not folding where git does. That is reproducible on demand —
/// override the detected setting to `false` on a repository whose
/// `core.ignorecase` is `true` — and the oracle must report the ignored tree as
/// wrongly indexed. If this test ever stops finding a divergence, the oracle has
/// gone blind and the two above are passing for no reason.
#[test]
fn the_oracle_detects_the_287_divergence_when_it_is_reintroduced() {
    if !git_available() {
        eprintln!("skipping: no git binary");
        return;
    }
    let dir = fixture(true);
    let root = dir.path();

    let mut not_folding = config_for(root);
    assert!(
        not_folding.folds_gitignore_case(),
        "the fixture must start out folding, or this reintroduces nothing"
    );
    not_folding.gitignore_case_insensitive = Some(false);

    let on_disk = every_file_on_disk(root);
    let ignored = git_ignored(root, &on_disk);
    let indexed = scout_members(root, &not_folding);

    let wrongly_indexed: Vec<_> = indexed.intersection(&ignored).collect();
    assert!(
        !wrongly_indexed.is_empty(),
        "the oracle found no divergence after reintroducing #287, so it cannot detect one"
    );
    assert!(
        wrongly_indexed
            .iter()
            .any(|rel| rel.contains("Vendor/Packages")),
        "the divergence should be the case-mismatched tree itself, got {wrongly_indexed:?}"
    );
}

/// Scout reads two things git does not, and both make it index *less*. Written
/// out here because the reconciliation is otherwise prose, and because a
/// regression in either would look like the oracle above simply passing.
#[test]
fn documented_deviations_only_ever_narrow_the_scope() {
    if !git_available() {
        eprintln!("skipping: no git binary");
        return;
    }
    let dir = fixture(false);
    let root = dir.path();
    let baseline = scout_members(root, &config_for(root));

    // `.ignore` is ripgrep's file. Git does not read it, so git's answer for
    // `src/main.cs` does not change while scout's does.
    std::fs::write(root.join(".ignore"), "main.cs\n").expect("write .ignore");
    let with_dot_ignore = scout_members(root, &config_for(root));
    assert!(
        baseline.contains("src/main.cs") && !with_dot_ignore.contains("src/main.cs"),
        ".ignore must narrow scout's scope below git's"
    );
    std::fs::remove_file(root.join(".ignore")).expect("remove .ignore");

    // Configured globs, same direction.
    let mut narrowed = config_for(root);
    narrowed.ignore = vec!["**/*.cs".to_string()];
    let with_globs = scout_members(root, &narrowed);
    assert!(
        with_globs.iter().all(|rel| !rel.ends_with(".cs")),
        "configured ignore globs must narrow scout's scope below git's"
    );

    // `index-hidden: false` drops the dotfiles git was happy to keep.
    let mut no_hidden = config_for(root);
    no_hidden.index_hidden = false;
    let without_hidden = scout_members(root, &no_hidden);
    assert!(
        baseline.contains(".github/workflows/ci.yml")
            && !without_hidden.contains(".github/workflows/ci.yml"),
        "index-hidden: false must narrow scout's scope below git's"
    );

    // Every deviation is a subset. Scout may index less than git allows; it must
    // never index more, which is the direction #287 failed in.
    //
    // `.ignore` is discounted from its own comparison: writing it put a new file
    // in the tree, and indexing a file that now exists is not the rule widening
    // scope. Everything else it did must still only remove.
    let dot_ignore_effect: BTreeSet<String> = with_dot_ignore
        .iter()
        .filter(|rel| *rel != ".ignore")
        .cloned()
        .collect();
    for (label, narrower) in [
        (".ignore", &dot_ignore_effect),
        ("configured globs", &with_globs),
        ("index-hidden: false", &without_hidden),
    ] {
        let added: Vec<_> = narrower.difference(&baseline).collect();
        assert!(
            added.is_empty(),
            "{label} added {added:?} rather than only removing files"
        );
    }
}
