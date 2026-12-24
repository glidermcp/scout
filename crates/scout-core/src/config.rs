//! `.glider/scout/config.toml` — optional user overrides.
//!
//! Everything has a default; an absent or empty file is the common case.
//! Unknown keys are rejected (deny_unknown_fields) so a typo'd override
//! fails loudly instead of being silently ignored.

use serde::Deserialize;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct ScoutConfig {
    /// Additional ignore globs applied on top of .gitignore semantics.
    #[serde(default)]
    pub ignore: Vec<String>,
    /// Frecency-based ranking boost; disable on filesystems where the
    /// LMDB store is unsafe (network drives).
    #[serde(default = "default_true")]
    pub frecency: bool,
    /// Index non-gitignored hidden files/dirs (`.github/`, `.vscode/`,
    /// `.env.example`, …). Default `true`: an always-on indexer has no
    /// interactive `--hidden` escape, and users expect to search these.
    /// `.gitignore` still excludes dot-junk; `.git`/`.glider` are always
    /// excluded regardless. Set `false` for exact plain-`rg` scope.
    #[serde(default = "default_true")]
    pub index_hidden: bool,
    /// Match `.gitignore`/`.ignore` patterns case-insensitively.
    ///
    /// Absent (the default) means **auto**: detected from the repository's own
    /// `core.ignorecase`, which git writes locally at `init`/`clone` and which
    /// is `true` on Windows and on a case-insensitive macOS volume. Set it
    /// explicitly to overrule the detection in either direction — a repository
    /// on a case-insensitive network mount under Linux, say.
    ///
    /// This is workspace *membership*, so it governs every tier: lexical,
    /// structural, the symbol outline, and the semantic store alike.
    /// See [`crate::git_config`] for why scout reads a git setting rg does not.
    #[serde(default)]
    pub gitignore_case_insensitive: Option<bool>,
    /// How much of the machine scout may use for parallel work — the exhaustive
    /// scan and the embedding build. Default `high`.
    #[serde(default)]
    pub load: LoadLevel,
    #[serde(default)]
    pub limits: Limits,
    /// Semantic (embedding) tier config. Off by default; `--semantic` or
    /// `enabled = true` opts in, and the tier then requires a provisioned model
    /// (adr-006).
    #[serde(default)]
    pub semantic: SemanticConfig,

    /// Derived state, not a setting: what [`Self::resolve_gitignore_case`]
    /// detected from the repository's `core.ignorecase`. It is the `auto`
    /// answer, consulted only when [`Self::gitignore_case_insensitive`] is
    /// unset, and `serde(skip)` keeps it unreachable from the config file —
    /// it describes the workspace, not the user's wishes. Read it through
    /// [`Self::folds_gitignore_case`] rather than directly.
    ///
    /// `None` is **no signal** (no repository, or no key) and is a different
    /// claim from `Some(false)`, which is a repository that positively recorded
    /// case sensitivity. Both resolve to "do not fold", so collapsing them would
    /// be invisible in behaviour — and would make
    /// [`Self::gitignore_case_source`] lie about where the answer came from,
    /// sending a user to `git config` when the real remedy is the scout knob.
    ///
    /// Detection is a filesystem read, and it must not be one per query:
    /// `walk_subtrees` rebuilds the walker for **every debounced watcher
    /// batch**. Hence resolve-once-and-carry.
    #[serde(skip)]
    pub detected_case_fold: Option<bool>,
}

impl Default for ScoutConfig {
    fn default() -> Self {
        ScoutConfig {
            ignore: Vec::new(),
            frecency: true,
            index_hidden: true,
            gitignore_case_insensitive: None,
            load: LoadLevel::default(),
            limits: Limits::default(),
            semantic: SemanticConfig::default(),
            detected_case_fold: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct Limits {
    /// Hard cap on `take`; larger requests are clamped (noted in hints).
    #[serde(default = "default_take_max")]
    pub take_max: usize,
    /// Hard cap on `maxPreviewChars`.
    #[serde(default = "default_preview_max")]
    pub preview_max: usize,
    /// **Obsolete: accepted and ignored.** A strict search used to stop
    /// counting here, which made `total` a lower bound and left a caller unable
    /// to ask how many matches a repository holds. Scans now always count every
    /// match in the files they read.
    ///
    /// The field stays declared because [`Limits`] denies unknown fields: a
    /// workspace whose `config.toml` sets it must keep starting. `server_status`
    /// reports it under `obsoleteSettings` so it can be removed.
    #[serde(default = "default_strict_count_cap")]
    pub strict_count_cap: usize,
    /// Fuzzy candidate pool size before paging.
    #[serde(default = "default_fuzzy_pool")]
    pub fuzzy_pool: usize,
    /// Upper bound on files parsed by one structural query. The literal
    /// prefilter usually keeps the real count far lower; this bounds the
    /// fan-out for a pattern with no literal token to filter on. Hitting it
    /// marks the result `partial` rather than truncating silently.
    #[serde(default = "default_structural_parse_cap")]
    pub structural_parse_cap: usize,
    /// Wall-clock budget for one exhaustive `find` scan. Exceeding it stops
    /// the scan (`partial`, `exhaustive: false`) after a sorted prefix of the
    /// scope, which the response discloses under `data.coverage`. Lower it
    /// where a fast partial answer beats a slow complete one; the default
    /// prefers completeness, since callers routinely misread a truncated
    /// scan as "this code does not exist" no matter how loudly the response
    /// discloses it.
    #[serde(default = "default_find_budget_ms")]
    pub find_budget_ms: u64,
    /// One absolute deadline for multi-root sync; 0 disables it.
    #[serde(default = "default_sync_budget_ms")]
    pub sync_budget_ms: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            take_max: default_take_max(),
            preview_max: default_preview_max(),
            strict_count_cap: default_strict_count_cap(),
            fuzzy_pool: default_fuzzy_pool(),
            structural_parse_cap: default_structural_parse_cap(),
            find_budget_ms: default_find_budget_ms(),
            sync_budget_ms: default_sync_budget_ms(),
        }
    }
}

/// How many of the machine's cores scout may put to work.
///
/// Scout is a resident background server sharing a machine with the thing the
/// user is actually doing — their editor, their build, and on a self-hosted
/// setup possibly their CI. Taking every core by default is how a helper becomes
/// the problem: during scout's own development, leaked servers at full tilt
/// starved a CI runner on the same host until unrelated jobs failed to spawn a
/// process at all. So the default leaves headroom, and taking the whole machine
/// is a thing you ask for.
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum LoadLevel {
    /// One worker. For a laptop on battery, or beside a heavy build.
    Low,
    /// Half the cores.
    Medium,
    /// Three quarters — the default. Fast, with the machine still usable.
    #[default]
    High,
    /// Every core. Fastest cold build; expect the rest of the machine to feel it.
    Full,
}

impl LoadLevel {
    /// Worker count for this level on this machine. Never zero, and never more
    /// than the machine has.
    pub fn workers(&self) -> usize {
        let cores = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1);
        match self {
            LoadLevel::Low => 1,
            LoadLevel::Medium => (cores / 2).max(1),
            LoadLevel::High => (cores * 3 / 4).max(1),
            LoadLevel::Full => cores,
        }
    }
}

fn default_true() -> bool {
    true
}
fn default_take_max() -> usize {
    200
}
fn default_preview_max() -> usize {
    2000
}
fn default_strict_count_cap() -> usize {
    10_000
}
fn default_fuzzy_pool() -> usize {
    1_000
}
fn default_structural_parse_cap() -> usize {
    2_000
}
fn default_sync_budget_ms() -> u64 {
    60_000
}
fn default_find_budget_ms() -> u64 {
    // Bounded from below by the field and from above by the caller.
    //
    // Floor: 8 s proved too tight on a 46k-file .NET monorepo (Windows, cold
    // page cache, semantic embedding build in flight) — whole-repo strict scans
    // went partial at ~11k of ~22k in-scope files, implying ~16 s to finish at
    // that rate, and every zero-match partial reads as "absent" to a caller no
    // matter how loudly `data.coverage` discloses it.
    //
    // Ceiling: the budget must stay under the deadline of the MCP client
    // waiting on it, or the partial and its continuation token never arrive and
    // an incomplete answer becomes no answer. The tightest deadline in this
    // repo's own harness is 30 s (`READ_TIMEOUT_LOCAL`), and the deadline is
    // still checked between units of work, so a starved scan can overshoot the
    // budget (see the roadmap's open budget-overrun entry).
    //
    // 20 s clears the observed floor and leaves headroom under a 30 s client.
    // Warm scans finish in well under a second regardless, so this lengthens
    // only the pathological case.
    20_000
}

/// Semantic-tier configuration (`[semantic]` table). The tier is **off by
/// default**. Enabling it starts an eager background embed of the whole
/// workspace, which cost 5,122 CPU-seconds on a 929-file repository and scales
/// with the tree (roadmap N1). That work lands before anyone asks for a semantic
/// search, so a workspace pays it only on request.
///
/// Enabling is therefore a first-class path, not a config-file secret:
/// `--semantic` on the command line (where MCP clients configure servers) or
/// `enabled = true` here. The first enabled start also downloads the model
/// (~86 MiB, once per user, into `~/.glidermcp/models/`). Provisioning stays in
/// the background and `find target=semantic` degrades to lexical until the tier
/// is ready, so enabling never blocks a start.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct SemanticConfig {
    /// Whether the semantic tier runs. Default **false**; set `true` (or pass
    /// `--semantic`) to enable embedding search and the one-time model
    /// download.
    #[serde(default = "default_semantic_enabled")]
    pub enabled: bool,
    /// Embedding model name (selects the download + the on-disk model dir).
    #[serde(default = "default_semantic_model")]
    pub model: String,
    /// Explicit model directory; `None` resolves to the shared per-user
    /// `~/.glidermcp/models/<model>` cache.
    #[serde(default)]
    pub model_path: Option<PathBuf>,
    /// Which compute device embeds the repository.
    ///
    /// `auto` (the default) means "the device that finishes a build first", and
    /// that is the **CPU on every platform**, including a macOS build carrying
    /// the Metal backend: measured on an M1 Pro, a cold build took 131.8 s on
    /// the CPU and 190.7 s on Metal.
    ///
    /// `metal` is therefore something a user asks for, and it buys a different
    /// thing — the same build spends ~30× less CPU, so it barely touches a
    /// machine somebody is working on. A device scout cannot provide never fails
    /// the tier: it falls back to the CPU and `server_status` reports why.
    #[serde(default)]
    pub device: SemanticDevice,
    /// Embedding dimensionality (arctic-embed-xs = 384).
    #[serde(default = "default_embedding_dims")]
    pub embedding_dims: usize,
    /// Chunk window size in lines (line-window fallback chunker).
    #[serde(default = "default_chunk_size")]
    pub chunk_size: usize,
    /// Chunk overlap in lines.
    #[serde(default = "default_chunk_overlap")]
    pub chunk_overlap: usize,
    /// Default number of results a semantic query returns.
    #[serde(default = "default_semantic_top_k")]
    pub top_k: usize,
    /// Globs withdrawn from the vector store **on top of** the built-in
    /// low-signal list (lockfiles, vendored trees, minified bundles, generated
    /// sources, translation catalogues).
    ///
    /// The built-in list is a record of the ecosystems scout has met, not a
    /// design, and it has been wrong three times: it did not know translation
    /// bundles until a Svelte repository, or the .NET SDK's `.deps.json` until
    /// a C# one. Both drowned real answers *and* dominated the build. This is
    /// how a repository fixes the next one without waiting for a release.
    ///
    /// Semantic-tier-only, like the built-in list: an excluded file stays
    /// lexically searchable, still matches structural patterns, and still
    /// appears in the symbol outline.
    #[serde(default)]
    pub exclude: Vec<String>,
    /// Globs embedded even when [`Self::exclude`] or the built-in list would
    /// withdraw them. **Wins over both.**
    ///
    /// The reverse case is real: a repository that vendors the code it actually
    /// works on, or generated clients people genuinely ask questions about.
    #[serde(default)]
    pub include: Vec<String>,
    /// Disk cap, in bytes, for the shared per-user embedding cache at
    /// `~/.glidermcp/embed-cache/`. That cache holds int8 chunk vectors keyed by
    /// content hash, so re-embedding the same content — a fresh git worktree, or
    /// a re-load — reads them from disk instead of recomputing the ~10-hour cold
    /// build. Least-recently-used entries are evicted once the cache exceeds this.
    /// Default 2 GiB; the vectors are small (int8, 384-dim), so this holds several
    /// large repositories. `0` disables the cache (every build re-embeds).
    #[serde(default = "default_embed_cache_cap_bytes")]
    pub embed_cache_cap_bytes: u64,
    /// Minutes with no semantic query after which the resident in-RAM index (and
    /// the embedding model it holds) is evicted, freeing that memory on an idle
    /// server. The next semantic query re-warms it from the on-disk store, which is
    /// embed-free (content hashes match), degrading to lexical with an ETA meanwhile.
    /// Default 30; `0` disables eviction (the index stays resident, as before).
    #[serde(default = "default_idle_evict_minutes")]
    pub idle_evict_minutes: u64,
}

/// The compute device for the embedding pass (`semantic.device`).
///
/// Kept in `scout-core` so the config layer names it without a dependency on the
/// retrieval spine. `scout-semantic` maps it onto the spine's own preference
/// type at load.
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum SemanticDevice {
    /// The device that finishes a build first. The CPU, on every platform today.
    #[default]
    Auto,
    /// The CPU, explicitly.
    Cpu,
    /// Apple Metal: slower to finish, far cheaper in CPU. Falls back to the CPU
    /// with a reason where this build or this machine cannot provide it.
    Metal,
}

/// Appends to `semantic.exclude`, `;`-separated. For a trial or a CI run
/// without editing the repository; the config file is the better home for
/// anything lasting, because it is checked in, shared, and reviewable.
pub const SEMANTIC_EXCLUDE_ENV: &str = "SCOUT_SEMANTIC_EXCLUDE";
/// Appends to `semantic.include`, `;`-separated.
pub const SEMANTIC_INCLUDE_ENV: &str = "SCOUT_SEMANTIC_INCLUDE";

impl SemanticConfig {
    /// Withdrawal globs: the configured list plus [`SEMANTIC_EXCLUDE_ENV`].
    pub fn exclude_globs(&self) -> Vec<String> {
        with_env(&self.exclude, SEMANTIC_EXCLUDE_ENV)
    }

    /// Re-admission globs: the configured list plus [`SEMANTIC_INCLUDE_ENV`].
    pub fn include_globs(&self) -> Vec<String> {
        with_env(&self.include, SEMANTIC_INCLUDE_ENV)
    }
}

fn with_env(configured: &[String], var: &str) -> Vec<String> {
    let mut out = configured.to_vec();
    out.extend(split_patterns(std::env::var(var).ok().as_deref()));
    out
}

/// Split a `;`-separated override, dropping blanks.
///
/// Kept pure and separately tested: reading the process environment is global
/// state, and setting it from a test races every other test in the binary.
fn split_patterns(raw: Option<&str>) -> Vec<String> {
    raw.unwrap_or_default()
        .split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

impl Default for SemanticConfig {
    fn default() -> Self {
        SemanticConfig {
            enabled: default_semantic_enabled(),
            model: default_semantic_model(),
            model_path: None,
            device: SemanticDevice::default(),
            embedding_dims: default_embedding_dims(),
            chunk_size: default_chunk_size(),
            chunk_overlap: default_chunk_overlap(),
            top_k: default_semantic_top_k(),
            exclude: Vec::new(),
            include: Vec::new(),
            embed_cache_cap_bytes: default_embed_cache_cap_bytes(),
            idle_evict_minutes: default_idle_evict_minutes(),
        }
    }
}

fn default_semantic_enabled() -> bool {
    false
}
fn default_embed_cache_cap_bytes() -> u64 {
    2 * 1024 * 1024 * 1024
}
fn default_semantic_model() -> String {
    "snowflake-arctic-embed-xs".to_string()
}
fn default_embedding_dims() -> usize {
    384
}
fn default_chunk_size() -> usize {
    40
}
fn default_chunk_overlap() -> usize {
    10
}
fn default_semantic_top_k() -> usize {
    20
}
fn default_idle_evict_minutes() -> u64 {
    30
}

impl ScoutConfig {
    /// Load from `config.toml` if present; defaults otherwise. A malformed
    /// file is an error (silently ignoring user config is worse than
    /// failing fast at startup).
    pub fn load(config_path: &Path) -> Result<Self, ConfigError> {
        match std::fs::read_to_string(config_path) {
            Ok(text) => toml::from_str(&text).map_err(|e| ConfigError::Parse {
                path: config_path.display().to_string(),
                message: e.to_string(),
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(ConfigError::Io {
                path: config_path.display().to_string(),
                message: e.to_string(),
            }),
        }
    }

    /// Whether the file spells out `semantic.enabled = false`.
    ///
    /// [`Self::load`] cannot answer this: serde fills an absent key from the
    /// default, so a parsed `false` looks identical whether the operator wrote
    /// it or not. The tier is off by default now, so an explicit `false` is
    /// redundant and `server_status` offers to let the operator drop it — which
    /// requires knowing they actually wrote it. A missing or malformed file is
    /// not this function's problem: it answers `false` and leaves the real
    /// error to `load`.
    /// Distinguish an explicit root setting from the default value.
    pub fn declares_semantic_enabled(config_path: &Path) -> bool {
        std::fs::read_to_string(config_path)
            .ok()
            .and_then(|text| toml::from_str::<toml::Value>(&text).ok())
            .and_then(|value| value.get("semantic")?.get("enabled")?.as_bool())
            .is_some()
    }

    pub fn declares_semantic_disabled(config_path: &Path) -> bool {
        let Ok(text) = std::fs::read_to_string(config_path) else {
            return false;
        };
        let Ok(value) = toml::from_str::<toml::Value>(&text) else {
            return false;
        };
        value
            .get("semantic")
            .and_then(|s| s.get("enabled"))
            .and_then(|e| e.as_bool())
            .is_some_and(|enabled| !enabled)
    }

    /// Whether the file sets `limits.strict-count-cap`, which no longer does
    /// anything.
    ///
    /// Same reason [`Self::declares_semantic_disabled`] exists: serde fills an
    /// absent key from the default, so a parsed `10000` looks identical whether
    /// the operator wrote it or not. Unlike that one, *any* value is obsolete —
    /// the setting has no effect at all now, rather than merely agreeing with
    /// the default.
    pub fn declares_strict_count_cap(config_path: &Path) -> bool {
        let Ok(text) = std::fs::read_to_string(config_path) else {
            return false;
        };
        let Ok(value) = toml::from_str::<toml::Value>(&text) else {
            return false;
        };
        value
            .get("limits")
            .and_then(|l| l.get("strict-count-cap"))
            .is_some()
    }

    /// Detect the workspace's `core.ignorecase` once, for
    /// [`Self::folds_gitignore_case`] to serve from then on.
    ///
    /// **Startup only — a running server never re-detects.** `sync` takes
    /// `&AppState`, so re-resolving would mean interior mutability on the config
    /// that every `&ScoutConfig` consumer would have to read through, and the
    /// value it guards changes when a repository is re-cloned, not mid-session.
    /// Editing `.git/config` by hand therefore takes effect on the next start.
    /// The same reasoning rules it out of the watcher's path, where it would be
    /// a filesystem read per debounced batch.
    pub fn resolve_gitignore_case(&mut self, root: &Path) {
        self.detected_case_fold = crate::git_config::ignores_case(root);
    }

    /// Whether the ignore matchers fold case. **The single answer every layer
    /// asks** — the walker's ignore files, the walker's overrides, and all three
    /// of the watcher's matchers. They must agree: a path one admits and another
    /// rejects is the disagreement that costs a re-walk and a read per file
    /// (see `ignore_rules::filter_agrees_with_walker`).
    ///
    /// The explicit knob is honored whether or not detection has run, so a
    /// caller that forgets [`Self::resolve_gitignore_case`] silently loses
    /// auto-detection — never the user's stated setting.
    pub fn folds_gitignore_case(&self) -> bool {
        self.gitignore_case_insensitive
            .or(self.detected_case_fold)
            .unwrap_or(false)
    }

    /// Where [`Self::folds_gitignore_case`]'s answer came from, for
    /// `server_status`. The value alone is not enough to act on: "scout is not
    /// folding" has a different fix depending on whether the repository said so
    /// or nobody asked.
    pub fn gitignore_case_source(&self) -> &'static str {
        match (self.gitignore_case_insensitive, self.detected_case_fold) {
            (Some(_), _) => "config: gitignore-case-insensitive",
            (None, Some(_)) => "git core.ignorecase",
            // No repository, no readable config, or no key. Reporting this as
            // `git core.ignorecase` would send a user to edit a setting that is
            // not there; the answer came from scout's own conservative default.
            (None, None) => "default (no git core.ignorecase found)",
        }
    }

    /// Force the folding answer without touching the filesystem. For tests and
    /// for callers that already know (the e2e harness builds fixtures with no
    /// `.git` at all).
    #[doc(hidden)]
    pub fn with_gitignore_case_folding(mut self, folds: bool) -> Self {
        self.gitignore_case_insensitive = Some(folds);
        self
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("failed to read config {path}: {message}")]
    Io { path: String, message: String },
    #[error("invalid config {path}: {message}")]
    Parse { path: String, message: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absent_file_yields_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let config = ScoutConfig::load(&dir.path().join("config.toml")).unwrap();
        assert_eq!(config, ScoutConfig::default());
        assert!(config.frecency);
        assert!(config.index_hidden, "hidden files indexed by default");
        assert_eq!(config.limits.take_max, 200);
        assert_eq!(config.limits.strict_count_cap, 10_000);
    }

    #[test]
    fn overrides_parse() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "frecency = false\nindex-hidden = false\nignore = [\"*.generated.*\"]\n\n[limits]\ntake-max = 100\n",
        )
        .unwrap();
        let config = ScoutConfig::load(&path).unwrap();
        assert!(!config.frecency);
        assert!(!config.index_hidden, "index-hidden override parses");
        assert_eq!(config.ignore, vec!["*.generated.*"]);
        assert_eq!(config.limits.take_max, 100);
        assert_eq!(config.limits.preview_max, 2000, "unset keys keep defaults");
    }

    #[test]
    fn gitignore_case_folding_is_auto_until_set() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");

        // Absent means auto: no signal yet, so nothing folds.
        std::fs::write(&path, "frecency = false\n").unwrap();
        let auto = ScoutConfig::load(&path).unwrap();
        assert_eq!(auto.gitignore_case_insensitive, None);
        assert!(!auto.folds_gitignore_case());

        for (value, expected) in [("true", true), ("false", false)] {
            std::fs::write(&path, format!("gitignore-case-insensitive = {value}\n")).unwrap();
            let config = ScoutConfig::load(&path).unwrap();
            assert_eq!(config.gitignore_case_insensitive, Some(expected));
            assert_eq!(config.folds_gitignore_case(), expected);
        }
    }

    /// The reported source must name where the answer actually came from.
    ///
    /// `Some(false)` from a repository and `None` from no repository both fold
    /// nothing, so the two are indistinguishable by behaviour — and a source
    /// that always said `git core.ignorecase` sent a user to edit a setting that
    /// was not there. The three cases have three different remedies.
    #[test]
    fn the_reported_source_separates_a_git_answer_from_the_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::write(repo.join(".git").join("config"), "[core]\n\tbare = false\n").unwrap();

        // A repository that records nothing: the answer is scout's default.
        let mut none_recorded = ScoutConfig::default();
        none_recorded.resolve_gitignore_case(repo);
        assert_eq!(none_recorded.detected_case_fold, None);
        assert!(!none_recorded.folds_gitignore_case());
        assert_eq!(
            none_recorded.gitignore_case_source(),
            "default (no git core.ignorecase found)"
        );

        // A repository that positively says "case sensitive" is a git answer,
        // even though it folds exactly as much as the case above: nothing.
        std::fs::write(
            repo.join(".git").join("config"),
            "[core]\n\tignorecase = false\n",
        )
        .unwrap();
        let mut recorded_false = ScoutConfig::default();
        recorded_false.resolve_gitignore_case(repo);
        assert_eq!(recorded_false.detected_case_fold, Some(false));
        assert!(!recorded_false.folds_gitignore_case());
        assert_eq!(
            recorded_false.gitignore_case_source(),
            "git core.ignorecase"
        );

        // And the knob names itself, whatever the repository said.
        let configured = ScoutConfig::default().with_gitignore_case_folding(true);
        assert_eq!(
            configured.gitignore_case_source(),
            "config: gitignore-case-insensitive"
        );
    }

    /// `detected_case_fold` is derived from the workspace, so the config file
    /// must not be able to reach it — `deny_unknown_fields` plus `serde(skip)`
    /// is what makes that true, and neither half is obvious from the struct.
    #[test]
    fn the_detected_value_is_not_a_config_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "detected-case-fold = true\n").unwrap();
        assert!(matches!(
            ScoutConfig::load(&path),
            Err(ConfigError::Parse { .. })
        ));
    }

    #[test]
    fn unknown_keys_fail_loudly() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "frecencyy = false\n").unwrap();
        assert!(matches!(
            ScoutConfig::load(&path),
            Err(ConfigError::Parse { .. })
        ));
    }

    #[test]
    fn an_explicit_semantic_disable_is_distinguishable_from_the_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        // Absent file: nothing to clean up.
        assert!(!ScoutConfig::declares_semantic_disabled(&path));
        // Absent key parses to the same `false` as an explicit one, which is
        // exactly why `load` cannot answer this.
        std::fs::write(
            &path,
            "[limits]
find-budget-ms = 500
",
        )
        .unwrap();
        assert!(!ScoutConfig::declares_semantic_disabled(&path));
        assert!(!ScoutConfig::load(&path).unwrap().semantic.enabled);
        std::fs::write(
            &path,
            "[semantic]
enabled = false
",
        )
        .unwrap();
        assert!(ScoutConfig::declares_semantic_disabled(&path));
        std::fs::write(
            &path,
            "[semantic]
enabled = true
",
        )
        .unwrap();
        assert!(!ScoutConfig::declares_semantic_disabled(&path));
    }

    #[test]
    fn semantic_tier_is_off_by_default_and_can_be_turned_on() {
        let s = ScoutConfig::default().semantic;
        assert!(
            !s.enabled,
            "off by default: the eager embed costs CPU-hours nobody asked for"
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        // An absent [semantic] table must also mean off, or a config written for
        // any other setting would silently enable the tier.
        std::fs::write(
            &path,
            "[limits]
find-budget-ms = 500
",
        )
        .unwrap();
        assert!(
            !ScoutConfig::load(&path).unwrap().semantic.enabled,
            "omitting the table keeps the default"
        );
        // And turning it on from the file stays possible.
        std::fs::write(
            &path,
            "[semantic]
enabled = true
",
        )
        .unwrap();
        assert!(
            ScoutConfig::load(&path).unwrap().semantic.enabled,
            "an explicit opt-in is honoured"
        );
        assert_eq!(s.model, "snowflake-arctic-embed-xs");
        assert_eq!(s.embedding_dims, 384);
        assert_eq!(s.model_path, None);
    }

    #[test]
    fn semantic_table_overrides_parse_and_reject_typos() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[semantic]\nenabled = true\nchunk-size = 60\ntop-k = 5\n",
        )
        .unwrap();
        let s = ScoutConfig::load(&path).unwrap().semantic;
        assert!(s.enabled);
        assert_eq!(s.chunk_size, 60);
        assert_eq!(s.top_k, 5);
        assert_eq!(s.chunk_overlap, 10, "unset keys keep defaults");

        std::fs::write(&path, "[semantic]\nenabld = true\n").unwrap();
        assert!(
            matches!(ScoutConfig::load(&path), Err(ConfigError::Parse { .. })),
            "a typo'd semantic key fails loudly"
        );
    }

    #[test]
    fn load_level_scales_with_the_machine_and_is_never_zero() {
        let cores = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1);
        assert_eq!(LoadLevel::Low.workers(), 1);
        assert_eq!(LoadLevel::Full.workers(), cores);
        for level in [
            LoadLevel::Low,
            LoadLevel::Medium,
            LoadLevel::High,
            LoadLevel::Full,
        ] {
            let w = level.workers();
            assert!(w >= 1, "{level:?} must leave at least one worker");
            assert!(w <= cores, "{level:?} must not exceed the machine");
        }
        // Ordered, and the default leaves headroom rather than taking the box.
        assert!(LoadLevel::Low.workers() <= LoadLevel::Medium.workers());
        assert!(LoadLevel::Medium.workers() <= LoadLevel::High.workers());
        assert!(LoadLevel::High.workers() <= LoadLevel::Full.workers());
        assert_eq!(LoadLevel::default(), LoadLevel::High);
    }

    #[test]
    fn load_level_is_configurable_by_name() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "load = \"full\"\n").unwrap();
        assert_eq!(ScoutConfig::load(&path).unwrap().load, LoadLevel::Full);

        std::fs::write(&path, "load = \"low\"\n").unwrap();
        assert_eq!(ScoutConfig::load(&path).unwrap().load, LoadLevel::Low);

        std::fs::write(&path, "").unwrap();
        assert_eq!(
            ScoutConfig::load(&path).unwrap().load,
            LoadLevel::High,
            "an absent setting keeps the headroom-leaving default"
        );

        std::fs::write(&path, "load = \"maximum\"\n").unwrap();
        assert!(
            matches!(ScoutConfig::load(&path), Err(ConfigError::Parse { .. })),
            "an unknown level fails loudly rather than silently picking one"
        );
    }

    #[test]
    fn the_semantic_device_defaults_to_auto_and_rejects_an_unknown_name() {
        assert_eq!(
            SemanticConfig::default().device,
            SemanticDevice::Auto,
            "auto is the default, and it resolves to the cpu on every platform"
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        for (text, want) in [
            ("[semantic]\ndevice = \"cpu\"\n", SemanticDevice::Cpu),
            ("[semantic]\ndevice = \"metal\"\n", SemanticDevice::Metal),
            ("[semantic]\ndevice = \"auto\"\n", SemanticDevice::Auto),
        ] {
            std::fs::write(&path, text).unwrap();
            assert_eq!(ScoutConfig::load(&path).unwrap().semantic.device, want);
        }
        // An unknown device must fail loudly rather than pick one silently — the
        // same rule `load` follows for an unknown level.
        std::fs::write(&path, "[semantic]\ndevice = \"cuda\"\n").unwrap();
        assert!(matches!(
            ScoutConfig::load(&path),
            Err(ConfigError::Parse { .. })
        ));
    }

    #[test]
    fn a_semicolon_separated_override_splits_and_drops_blanks() {
        // Parsed apart from the process environment on purpose: reading env is
        // global state, and setting it from a test races every other test in
        // the binary.
        assert_eq!(split_patterns(None), Vec::<String>::new());
        assert_eq!(split_patterns(Some("")), Vec::<String>::new());
        assert_eq!(split_patterns(Some("   ")), Vec::<String>::new());
        assert_eq!(
            split_patterns(Some("build/**; dist/** ;;**/*.snap")),
            vec!["build/**", "dist/**", "**/*.snap"]
        );
    }

    #[test]
    fn semantic_filter_lists_default_to_empty() {
        // The store version is built from these, so the default has to be the
        // empty case exactly -- see `version_string`.
        let cfg = SemanticConfig::default();
        assert!(cfg.exclude.is_empty() && cfg.include.is_empty());
    }
}
