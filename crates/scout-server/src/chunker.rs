//! The structural chunker: embed whole declarations, not blind line windows.
//!
//! This is the server-layer composition the layering rule calls for — it needs
//! both `scout-structural` (to find declaration boundaries) and `scout-retrieval`
//! (the `Chunker` seam + line-window primitives), which no single tier crate may
//! bridge. It plugs into the semantic engine through [`scout_retrieval::Chunker`]
//! exactly like the model embedder plugs in.
//!
//! For a file whose language has a linked grammar, it builds a **non-overlapping
//! cover** whose boundaries follow the code: each top-level declaration becomes
//! one chunk when it fits the byte cap; an oversized one is opened up and its
//! members chunked instead; the code between declarations (imports, module-level
//! statements) is line-windowed so nothing is left unsearchable. Anything with no
//! grammar, or that parses to no declarations, falls back to plain line windows —
//! identical to the pre-B4.4 behaviour.

use globset::{Glob, GlobSet, GlobSetBuilder};
use scout_lexical::language::language_of;
use scout_retrieval::{
    Chunk, Chunker, MAX_CHUNK_BYTES, chunk_span, indexable_text, line_starts_of, line_window,
    snap_to_lines,
};
use scout_structural::{declarations, grammar_for};
use std::ops::Range;

/// Lockfiles, by exact file name. Every one is a dependency-resolution artifact:
/// thousands of near-identical stanzas, written by a tool, read by nobody.
const LOCKFILES: &[&str] = &[
    "package-lock.json",
    "npm-shrinkwrap.json",
    "pnpm-lock.yaml",
    "yarn.lock",
    "bun.lock",
    "bun.lockb",
    "cargo.lock",
    "poetry.lock",
    "pipfile.lock",
    "uv.lock",
    "gemfile.lock",
    "composer.lock",
    "packages.lock.json",
    "go.sum",
    "gradle.lockfile",
    "mix.lock",
    "pubspec.lock",
    "flake.lock",
];

/// Directory prefixes holding third-party code. `node_modules` and `target` are
/// usually gitignored and never reach here, but a repository that vendors its
/// dependencies deliberately commits them, and that is exactly the case where
/// they would swamp the store.
const VENDOR_DIRS: &[&str] = &["vendor/", "third_party/", "thirdparty/", "node_modules/"];

/// Package-manager stores and restore output that a repository sometimes
/// **commits**, so `.gitignore` never withdraws them.
///
/// Every entry here is a directory no human writes into. The bar for admission
/// to this list is that the lowercased segment cannot plausibly be a
/// hand-authored source directory — which is why it is shorter than the obvious
/// candidates:
///
/// - **`packages/` is absent, deliberately.** It is a real source directory in
///   this very monorepo and in every Unity project (`Packages/manifest.json` is
///   hand-edited). NuGet's restore tree is caught by [`is_nuget_package_layout`]
///   on its `<Id>.<Version>/` shape instead, which `packages/web/src/` cannot
///   match.
/// - **`pods/` is absent.** `is_low_signal` lowercases, so CocoaPods' `Pods/` is
///   indistinguishable from a Kubernetes repository's `pods/` manifests.
/// - **`bin/`, `obj/`, `deps/` are absent** — all three are ordinary directory
///   names, and the first two are gitignored in any repository that has them.
const DEPENDENCY_DIRS: &[&str] = &[
    // Yarn Berry keeps its own runtime in the repository on purpose: `.yarn/`
    // is gitignored except for `releases/`, which holds a multi-megabyte yarn
    // binary that every clone is expected to carry. On the reporting repository
    // `.yarn/releases/yarn-1.22.22.cjs` was the single costliest file in the
    // store — 7,490 chunks, ~3.2% of it — for a file nobody will ever ask a
    // question about.
    ".yarn/releases/",
    ".yarn/cache/",
    ".yarn/plugins/",
    ".yarn/unplugged/",
    ".yarn/sdks/",
    // Older JS package stores. Both names are unambiguous.
    "bower_components/",
    "jspm_packages/",
    // Python environments, committed more often than anyone admits to.
    "site-packages/",
    "dist-packages/",
    "__pypackages__/",
    // Gradle's wrapper: a checked-in jar and its properties file.
    "gradle/wrapper/",
    // NuGet's global-packages folder, which a repository pins in-tree by setting
    // `NUGET_PACKAGES` or `globalPackagesFolder` in `nuget.config`. The dotted
    // name is unambiguous, unlike the bare `packages/` this list refuses.
    ".nuget/packages/",
];

/// Yarn Plug'n'Play's generated resolution tables — a dependency graph written
/// as executable JavaScript, committed by design, and the same class of content
/// as a lockfile. `.pnp.js` is Yarn 1's spelling of `.pnp.cjs`; a repository that
/// never migrated to Berry commits that one instead.
const PNP_FILES: &[&str] = &[".pnp.cjs", ".pnp.js", ".pnp.data.json", ".pnp.loader.mjs"];

/// The directories NuGet lays out *inside* a restored package. Paired with the
/// `<Id>.<Version>` segment above them, they are what distinguishes a restore
/// tree from a source directory that merely happens to be called `packages`.
const NUGET_LAYOUT_DIRS: &[&str] = &[
    "lib",
    "ref",
    "runtimes",
    "tools",
    "build",
    "buildtransitive",
    "buildmultitargeting",
    "content",
    "contentfiles",
    "analyzers",
    "native",
];

/// Whether `lower` is at or under directory `dir` at any depth (`dir` ends in
/// `/`). Both arguments are already lowercased.
fn under_dir(lower: &str, dir: &str) -> bool {
    lower.starts_with(dir) || lower.contains(&format!("/{dir}"))
}

/// A restored NuGet package: a path segment shaped `<Id>.<Version>` immediately
/// followed by one of [`NUGET_LAYOUT_DIRS`].
///
/// This is the rule that reclaims the reported repository's largest share. Its
/// `Initech/Packages/` tree held 286 XML doc files totalling 105 MB, four of
/// which were among the five costliest files in the store — every one of them a
/// compiler-emitted API dump shipped beside a DLL.
///
/// **Both halves are required.** The `<Id>.<Version>` test alone would withdraw
/// a source directory that happens to carry a version in its name, and the
/// layout-directory test alone would withdraw every `lib/` in existence.
/// Together they describe a restore tree and essentially nothing else.
///
/// Accepted false positive: a hand-made directory like `v1.2.3/lib/…` matches.
/// That shape is a versioned artifact drop in practice, and the cost is bounded
/// — a withdrawn file stays lexically searchable, still matches structural
/// patterns, and still appears in the symbol outline.
/// NuGet writes **two** layouts, and a repository can commit either.
///
/// - `packages.config` restore, one segment: `Newtonsoft.Json.13.0.1/lib/…`
/// - `PackageReference` restore, two segments: `newtonsoft.json/13.0.3/lib/…`,
///   the shape under `.nuget/packages/` and under a repository-local
///   `NUGET_PACKAGES` folder.
///
/// The second form splits the id from the version, so the one-segment test
/// cannot see it: `13.0.3` opens with a digit and has no id in front of it.
fn is_nuget_package_layout(lower: &str) -> bool {
    let segments: Vec<&str> = lower.split('/').collect();
    let legacy = segments
        .windows(2)
        .any(|w| looks_like_package_id_version(w[0]) && NUGET_LAYOUT_DIRS.contains(&w[1]));
    let modern = segments.windows(3).any(|w| {
        // The id segment must not itself be a version, or `1.0/2.0/lib` — which
        // is nobody's package — would match.
        !w[0].is_empty()
            && !is_version(w[0], 2)
            // **Three** components, not two. Here the id is any segment at all,
            // so the version is the only discriminator, and `docs/1.0/lib/` is
            // otherwise indistinguishable from `serilog/2.12.0/lib/`. NuGet
            // publishes SemVer, so a real restored package always has three.
            && is_version(w[1], 3)
            && NUGET_LAYOUT_DIRS.contains(&w[2])
    });
    legacy || modern
}

/// A NuGet version of at least `min_parts` numeric components: `13.0.3`,
/// `4.5.5`, `8.0.0-preview3`. A directory called `v2` or `3` is not one.
///
/// SemVer's prerelease and build metadata are **cut off, not parsed**. Both may
/// contain dots and hyphens — `1.0.0-alpha.beta`, `1.0.0-alpha-beta`,
/// `1.0.0+build.5` — so validating the dot-split component by component rejects
/// real published versions and leaves their payloads embedded. Only the numeric
/// core in front of the first `-` or `+` decides.
fn is_version(text: &str, min_parts: usize) -> bool {
    let core = text.split(['-', '+']).next().unwrap_or(text);
    let parts: Vec<&str> = core.split('.').collect();
    parts.len() >= min_parts && parts.iter().all(|p| is_numeric(p))
}

/// Whether `segment` reads as `<Id>.<Version>`, e.g.
/// `awssdk.simplesystemsmanagement.3.7.102.6` or `newtonsoft.json.13.0.1-beta1`.
///
/// Every `.` is tried as the split point, rather than cutting at the first
/// numeric component. A package id may carry a numeric component of its own —
/// `7-Zip.CommandLine.18.1.0`, `Foo.7.Bar.1.0.0` — and cutting at the first one
/// hands the version test a trailing id fragment, which it rejects, leaving the
/// restored payload in the store.
fn looks_like_package_id_version(segment: &str) -> bool {
    segment
        .match_indices('.')
        .any(|(dot, _)| !segment[..dot].is_empty() && is_version(&segment[dot + 1..], 2))
}

fn is_numeric(part: &str) -> bool {
    !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit())
}

/// Python's generated distribution metadata, in both spellings: the legacy
/// `*.egg-info` and the wheel-era `*.dist-info`, plus the `METADATA`,
/// `PKG-INFO` and `RECORD` files inside either.
///
/// `.dist-info` is the one that turns up outside a `site-packages/` tree:
/// `pip install --target deps` writes `deps/<name>-<version>.dist-info/METADATA`
/// straight into the repository, so a committed vendor directory carries it
/// where none of the environment directories above would match.
fn is_python_dist_metadata(lower: &str) -> bool {
    lower
        .split('/')
        .any(|segment| segment.ends_with(".egg-info") || segment.ends_with(".dist-info"))
}

/// Directories holding translation catalogues. A `.json` directly inside one is
/// a message bundle: the same keys in every file, one language each.
///
/// They behave exactly like lockfiles in the store. Measured on a 300-file
/// repository, `fr.json`, `ru.json` and `uk.json` took the **top three places**
/// for a question about file watchers — a subject none of them mentions —
/// because a wall of short translated strings sits at a mediocre distance from
/// every query. The answer to a question is the code that reads a message key,
/// never the catalogue that stores it in Ukrainian.
const MESSAGE_DIRS: &[&str] = &["messages/", "locales/", "i18n/", "translations/", "lang/"];

/// Whether a path is machine-generated and therefore worth no vector.
///
/// **This filter is semantic-tier-only, and that is the whole point.** It is not
/// an ignore rule: an excluded file stays fully lexically searchable, still
/// matches structural patterns, and still appears in the symbol outline. The only
/// thing it loses is a natural-language route to it — which it never had in any
/// useful sense, because nobody asks a question in prose whose answer is a
/// lockfile stanza.
///
/// The cost of *not* filtering is not merely wasted work. Files with no linked
/// grammar fall back to line windows, so a 10k-line lockfile becomes hundreds of
/// large, near-identical, low-information chunks. Their embeddings land at a
/// mediocre distance from *every* query, which both crowds genuinely relevant
/// prose out of the top-k and compresses the score range until ranking carries no
/// signal — measured on this repository at 0.590–0.601 across wholly unrelated
/// documents, with `pnpm-lock.yaml` twice in the top six of a question whose
/// answer was in an ADR.
///
/// A false positive here is cheap (one file unreachable by prose query, still
/// reachable four other ways); a false negative is what the paragraph above
/// describes. So the list leans inclusive, and it stays a list rather than a
/// content heuristic because a name test is deterministic, explainable, and
/// cannot change its mind about a file between two runs.
pub(crate) fn is_low_signal(path: &str) -> bool {
    is_vendored(path) || is_generated(path)
}

/// Third-party code the repository carries but did not author: vendored trees and
/// package-manager stores. The review primitive (`changed_symbols`, FR1) reports
/// this as `vendored`, a status distinct from `generated`.
///
/// Package-manager stores and restore output a repository committed, so no ignore
/// rule withdrew them. Post-#287 these reach the tier only in that case: where the
/// tree is gitignored, workspace membership already dropped it and the semantic
/// tier never sees the path at all.
pub(crate) fn is_vendored(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    VENDOR_DIRS.iter().any(|d| under_dir(&lower, d))
        || DEPENDENCY_DIRS.iter().any(|d| under_dir(&lower, d))
        || is_nuget_package_layout(&lower)
        || is_python_dist_metadata(&lower)
}

/// Machine-produced output of the repository's own sources or configuration:
/// lockfiles, minified bundles and their maps, translation catalogues, and the
/// conventional generated-code markers. FR1 reports this as `generated`, a status
/// distinct from `vendored`.
pub(crate) fn is_generated(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let name = lower.rsplit('/').next().unwrap_or(&lower);
    if LOCKFILES.contains(&name) || PNP_FILES.contains(&name) {
        return true;
    }
    // Minified or bundled output, and the source maps that accompany it.
    if name.ends_with(".min.js")
        || name.ends_with(".min.mjs")
        || name.ends_with(".min.css")
        || name.ends_with(".js.map")
        || name.ends_with(".mjs.map")
        || name.ends_with(".css.map")
    {
        return true;
    }
    // A translation catalogue: a gettext/XLIFF file anywhere, or a JSON message
    // bundle directly inside a conventional messages directory (see
    // `MESSAGE_DIRS`). The directory test keeps `src/i18n/format.ts` — code that
    // *does* the translating — fully embedded.
    if name.ends_with(".po")
        || name.ends_with(".pot")
        || name.ends_with(".xlf")
        || name.ends_with(".xliff")
    {
        return true;
    }
    if name.ends_with(".json")
        && MESSAGE_DIRS
            .iter()
            .any(|d| lower.starts_with(d) || lower.contains(&format!("/{d}")))
    {
        // A catalogue names its language, in one of the two layouts in use:
        // `messages/fr.json`, or `locales/en/translation.json`. Requiring the
        // locale keeps `i18n/config.json` — settings, not strings.
        let stem = name.trim_end_matches(".json");
        let parent_dir = lower.rsplit('/').nth(1).unwrap_or("");
        if looks_like_locale(stem) || looks_like_locale(parent_dir) {
            return true;
        }
    }
    // The .NET SDK's build output. `.deps.json` is that ecosystem's lockfile in
    // everything but name — a generated dependency graph, one near-identical
    // stanza per assembly — and the existing `packages.lock.json` entry covers
    // only NuGet's restore file, not the SDK's. Measured on a 341-file C#
    // repository: a single 61 KB `.deps.json` took the **top two places** for a
    // question about file watchers, and was also the one file dominating the
    // build at 2.9x the share a worker carries. Nobody writes one by hand.
    if name.ends_with(".deps.json") || name.ends_with(".runtimeconfig.json") {
        return true;
    }
    // Conventional generated-code markers across the ecosystems scout indexes.
    name.contains(".generated.")
        || name.ends_with(".designer.cs")
        || name.ends_with(".g.cs")
        || name.ends_with(".g.i.cs")
        || name.ends_with(".pb.go")
        || name.ends_with("_pb2.py")
        || name.ends_with("_pb2_grpc.py")
        || name.ends_with("_pb.js")
        || name.ends_with(".pb.cc")
        || name.ends_with(".pb.h")
}

/// Whether `token` is a locale tag: `en`, `pt-br`, `zh-hans`, `zh-hans-cn`,
/// `sr_latn_rs`. `token` arrives lowercased.
///
/// Reads the BCP-47 subtags rather than splitting once, because a catalogue is
/// commonly named with all three — `zh-Hans-CN`, `sr-Latn-RS` — and a
/// language-plus-remainder test rejects those on the second separator, leaving
/// exactly the files this filter exists to withdraw.
///
/// Deliberately narrow, because it is the half of the message-bundle test that
/// carries the risk: the directory half alone would withdraw every `.json` in a
/// folder called `i18n/`, including the settings that configure translation.
/// Reading script and region by their real shapes rather than as "2–4
/// alphanumerics" is what keeps a name like `api-v2-test` out.
fn looks_like_locale(token: &str) -> bool {
    let mut subtags = token.split(['-', '_']);
    let Some(language) = subtags.next() else {
        return false;
    };
    if !(2..=3).contains(&language.len()) || !language.bytes().all(|b| b.is_ascii_lowercase()) {
        return false;
    }
    // An optional 4-letter script, then an optional region: two letters, or
    // three digits (the UN M.49 form, as in `es-419`).
    let is_script = |s: &str| s.len() == 4 && s.bytes().all(|b| b.is_ascii_alphabetic());
    let is_region = |s: &str| {
        (s.len() == 2 && s.bytes().all(|b| b.is_ascii_alphabetic()))
            || (s.len() == 3 && s.bytes().all(|b| b.is_ascii_digit()))
    };
    let mut next = subtags.next();
    if next.is_some_and(is_script) {
        next = subtags.next();
    }
    if next.is_some_and(is_region) {
        next = subtags.next();
    }
    next.is_none()
}

/// The repository's own admission rules, layered over [`is_low_signal`].
///
/// Compiled once at construction: `admits` runs for every path in every batch,
/// and a `GlobSet` matches all patterns in one pass.
#[derive(Default)]
struct ConfiguredFilter {
    /// Withdrawn on top of the built-in list.
    exclude: Option<GlobSet>,
    /// Embedded regardless — beats `exclude` *and* the built-in list.
    include: Option<GlobSet>,
    /// The identity that goes into the store version. Empty when nothing is
    /// configured; see [`Chunker::filter_id`].
    id: String,
}

impl ConfiguredFilter {
    /// Compile the two lists. An unparseable glob is dropped rather than
    /// failing the tier: a typo in config must not take semantic search down,
    /// and the pattern still appears in `id`, so fixing the typo re-versions
    /// the store exactly as any other edit would.
    fn new(exclude: &[String], include: &[String]) -> Self {
        if exclude.is_empty() && include.is_empty() {
            return ConfiguredFilter::default();
        }
        ConfiguredFilter {
            exclude: compile(exclude),
            include: compile(include),
            id: filter_identity(exclude, include),
        }
    }
}

fn compile(patterns: &[String]) -> Option<GlobSet> {
    let mut builder = GlobSetBuilder::new();
    let mut any = false;
    for p in patterns {
        if let Ok(g) = Glob::new(p) {
            builder.add(g);
            any = true;
        }
    }
    any.then(|| builder.build().ok()).flatten()
}

/// A short, stable identity for a pair of pattern lists.
///
/// Sorted before hashing, so reordering the same globs in config does not
/// discard the store — only changing *which* globs are set does. Each list is
/// length-prefixed so `exclude = ["a"]` and `include = ["a"]` cannot collide.
fn filter_identity(exclude: &[String], include: &[String]) -> String {
    use sha2::{Digest as _, Sha256};
    let mut hasher = Sha256::new();
    for (label, patterns) in [("x", exclude), ("i", include)] {
        let mut sorted: Vec<&str> = patterns.iter().map(String::as_str).collect();
        sorted.sort_unstable();
        sorted.dedup();
        hasher.update(format!("{label}{}\n", sorted.len()));
        for p in sorted {
            hasher.update(p);
            hasher.update(b"\n");
        }
    }
    // 8 hex chars: this distinguishes configurations, it does not defend
    // against an adversary choosing one.
    hex8(&hasher.finalize())
}

fn hex8(bytes: &[u8]) -> String {
    bytes[..4].iter().map(|b| format!("{b:02x}")).collect()
}

pub struct DeclarationChunker {
    /// Line-window knobs for the gaps between declarations, oversized-declaration
    /// leaves, and the whole-file fallback.
    size: usize,
    overlap: usize,
    filter: ConfiguredFilter,
}

impl DeclarationChunker {
    /// With the repository's own `semantic.exclude` / `semantic.include` globs.
    pub fn with_filter(
        size: usize,
        overlap: usize,
        exclude: &[String],
        include: &[String],
    ) -> Self {
        DeclarationChunker {
            size,
            overlap,
            filter: ConfiguredFilter::new(exclude, include),
        }
    }

    fn line_windows(&self, text: &str) -> Vec<Chunk> {
        line_window(text, self.size, self.overlap)
    }
}

impl Chunker for DeclarationChunker {
    fn chunk(&self, path: &str, bytes: &[u8]) -> Option<Vec<Chunk>> {
        // Machine-generated files carry no natural-language meaning, and a large
        // one costs far more than it can ever return (see `is_low_signal`).
        // Asked through `admits` rather than calling `is_low_signal` directly,
        // so the early gate and this one can never disagree about a path.
        if !self.admits(path) {
            return None;
        }
        let text = indexable_text(bytes)?;
        // No linked grammar → line windows (the fallback, unchanged behaviour).
        let Some(grammar) = language_of(path).and_then(grammar_for) else {
            return Some(self.line_windows(text));
        };
        let decls = declarations(text, grammar);
        if decls.is_empty() {
            // A covered language that happens to have no declarations (a script,
            // a data file) — line-window it rather than emit nothing.
            return Some(self.line_windows(text));
        }
        let line_starts = line_starts_of(text);
        let roots = build_forest(text, &line_starts, decls);
        let mut out = Vec::new();
        self.cover(text, &line_starts, 0..text.len(), &roots, &mut out);
        Some(out)
    }

    /// Identifies these boundaries in the persisted store's version, so a store
    /// built by a different chunker is discarded rather than silently reused.
    ///
    /// **Bump this whenever the emitted boundaries change** — a new declaration
    /// kind, a change to the cover, a different byte cap. Freshness is keyed on
    /// each *file's* content hash, so an unchanged file is skipped on startup
    /// and would serve chunks cut by the old rules forever; the version string
    /// is the only thing that can see the difference. `v2`: JS function-valued
    /// bindings, class-field arrows, and TS generators became declarations.
    /// `v3`: the C# hardening — properties, events, delegates, indexers,
    /// operators, finalizers, local functions, and field-bound lambdas became
    /// declarations, which moved the boundaries in every C# repo.
    /// `v4`: [`is_low_signal`] withdrew lockfiles, vendored trees, minified
    /// bundles, and generated sources from the store. This is a boundary change
    /// in the strictest sense — those files now emit *no* chunks — and it is
    /// exactly the case the version exists for: freshness is keyed on each file's
    /// content hash, and a lockfile nobody edited would otherwise keep serving the
    /// chunks it already had, forever. The bump discards those stores so the
    /// withdrawal actually takes effect.
    /// `v5`: markdown gained a grammar, so a document is cut at its heading
    /// boundaries instead of at blind 40-line windows. Every `.md` boundary in
    /// every store moved, and prose is the content most likely to sit unedited
    /// for years, so nothing but this bump could dislodge the old windows. The
    /// same version also withdrew translation catalogues and the .NET SDK's
    /// `.deps.json`/`.runtimeconfig.json` output; `v5` is unreleased, so those
    /// ride along rather than costing a second re-embed.
    ///
    /// **A pure withdrawal no longer needs a bump, and the `v4` note above is
    /// now history rather than instruction.** It was written when
    /// `SemanticEngine::plan_for` read and hashed a file before consulting the
    /// chunker, so an unedited lockfile matched on its hash and returned early,
    /// keeping the chunks it already had forever — only a version change could
    /// dislodge them. `plan_for` now asks `admits` *first*, before the file is
    /// opened, and hands a path it rejects to `unreadable_plan`, which yields a
    /// `NoChunks` plan whenever the store holds real chunks for it. The warmer
    /// reconciles the full membership on every start, warm store included, so a
    /// newly-withdrawn file is pruned on the next run at the cost of one extra
    /// `admits` call and no I/O.
    ///
    /// So: bump for a **boundary** change — a new declaration kind, a different
    /// cover, a changed byte cap — because vectors already written would then
    /// describe cuts the current chunker would not make. Do not bump merely to
    /// add a name to [`is_low_signal`]; that discards every store in the world
    /// and re-embeds every repository to delete a handful of files.
    /// `withdrawal_prunes_an_existing_store_without_a_version_bump` in
    /// `scout-semantic` holds that property, because it is the whole reason this
    /// paragraph can be believed.
    ///
    fn scheme(&self) -> &'static str {
        "decl-v5"
    }

    /// The language is what makes chunking path-dependent: with a linked grammar
    /// this cuts declaration boundaries that differ per language, so the same
    /// bytes under `.rs` and under `.go` must not share cached vectors. Without a
    /// grammar it falls to line windows (see [`Self::chunk`]), whose output
    /// depends only on the bytes — so those files return the empty default and
    /// share one cache entry across extensions, exactly like a plain line-window
    /// chunker.
    fn output_key(&self, path: &str) -> std::borrow::Cow<'static, str> {
        match language_of(path) {
            Some(lang) if grammar_for(lang).is_some() => std::borrow::Cow::Borrowed(lang),
            _ => std::borrow::Cow::Borrowed(""),
        }
    }

    fn chunk_window_id(&self) -> String {
        // The window governs the gaps between declarations, oversized-declaration
        // leaves, and the whole-file fallback — so it moves the boundaries for
        // grammar and non-grammar files alike, and belongs in the cache namespace.
        format!("s{}o{}", self.size, self.overlap)
    }

    /// [`is_low_signal`] asked from the path alone, so the semantic engine can
    /// skip the read entirely instead of reading and hashing a lockfile it was
    /// always going to discard. This decides nothing new — it is the gate
    /// `chunk` applies, moved to where it costs nothing.
    fn admits(&self, path: &str) -> bool {
        // `include` first, and unconditionally: it is the only way a repository
        // can overrule a built-in withdrawal, so anything that ran before it
        // would make it advisory.
        if self
            .filter
            .include
            .as_ref()
            .is_some_and(|g| g.is_match(path))
        {
            return true;
        }
        if self
            .filter
            .exclude
            .as_ref()
            .is_some_and(|g| g.is_match(path))
        {
            return false;
        }
        !is_low_signal(path)
    }

    fn filter_id(&self) -> String {
        self.filter.id.clone()
    }
}

impl DeclarationChunker {
    /// Cover `region` with its direct child declarations, recursing into any that
    /// are too big to embed whole. `region` and every child range are already
    /// line-snapped, so the cursor stays line-aligned and emitted chunks never
    /// overlap.
    fn cover(
        &self,
        text: &str,
        line_starts: &[usize],
        region: Range<usize>,
        children: &[DeclNode],
        out: &mut Vec<Chunk>,
    ) {
        let mut cursor = region.start;
        for child in children {
            // Skip a child already covered by an earlier (rare same-line) sibling.
            if child.range.end <= cursor {
                continue;
            }
            let start = child.range.start.max(cursor);
            // The gap before the declaration — emit it, but not if it is only
            // whitespace (blank lines between declarations aren't worth a vector).
            if start > cursor && !text[cursor..start].trim().is_empty() {
                out.extend(chunk_span(
                    text,
                    line_starts,
                    cursor..start,
                    self.size,
                    self.overlap,
                ));
            }
            let range = start..child.range.end;
            if child.children.is_empty()
                || (range.len() <= MAX_CHUNK_BYTES && !is_container(child.kind))
            {
                // Fits, or is a leaf too big to open up — one chunk if it fits,
                // else line-windowed (chunk_span decides).
                out.extend(chunk_span(
                    text,
                    line_starts,
                    range,
                    self.size,
                    self.overlap,
                ));
            } else {
                // Too big and has members: chunk the members instead.
                self.cover(text, line_starts, range, &child.children, out);
            }
            cursor = child.range.end;
        }
        // Trailing code after the last declaration.
        if cursor < region.end && !text[cursor..region.end].trim().is_empty() {
            out.extend(chunk_span(
                text,
                line_starts,
                cursor..region.end,
                self.size,
                self.overlap,
            ));
        }
    }
}

/// A declaration and the declarations nested inside it.
struct DeclNode {
    range: Range<usize>,
    kind: &'static str,
    children: Vec<DeclNode>,
}

/// Purely organizational containers, which are opened into their members even
/// when they would fit the byte cap. A C# file is typically one `namespace`
/// wrapping everything, and a Rust `mod tests` wraps every test — emitting those
/// whole would collapse a whole file back into one blurred vector, which is
/// exactly what declaration chunking exists to avoid. Types (`class`, `struct`,
/// `impl`) are *not* containers in this sense: they are coherent units worth
/// embedding whole when they fit.
///
/// A markdown `section` is the same shape of thing: a document's `#` title
/// wraps every one of its topics, so emitting it whole would put the entire
/// file back into one vector. A section with no subsections is a leaf and is
/// embedded whole, which is the unit a prose query actually wants.
fn is_container(kind: &str) -> bool {
    matches!(kind, "namespace" | "module" | "section")
}

/// Build the containment forest from `declarations`' pre-order output (a parent
/// precedes the members it contains). Ranges are line-snapped here so the whole
/// cover works in line-aligned coordinates.
fn build_forest(
    text: &str,
    line_starts: &[usize],
    decls: Vec<scout_structural::Declaration>,
) -> Vec<DeclNode> {
    let mut roots: Vec<DeclNode> = Vec::new();
    let mut stack: Vec<DeclNode> = Vec::new();
    for d in decls {
        let kind = d.kind;
        let range = snap_to_lines(text, line_starts, d.byte_range);
        if range.is_empty() {
            continue;
        }
        // Pop any open declarations that do not contain this one; the nearest
        // remaining one (if any) is this declaration's parent.
        while let Some(top) = stack.last() {
            if top.range.start <= range.start && range.end <= top.range.end {
                break;
            }
            let done = stack.pop().expect("stack non-empty in loop");
            attach(&mut stack, &mut roots, done);
        }
        stack.push(DeclNode {
            range,
            kind,
            children: Vec::new(),
        });
    }
    while let Some(done) = stack.pop() {
        attach(&mut stack, &mut roots, done);
    }
    roots
}

fn attach(stack: &mut [DeclNode], roots: &mut Vec<DeclNode>, node: DeclNode) {
    match stack.last_mut() {
        Some(parent) => parent.children.push(node),
        None => roots.push(node),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunks(path: &str, src: &str) -> Vec<Chunk> {
        DeclarationChunker::with_filter(40, 10, &[], &[])
            .chunk(path, src.as_bytes())
            .expect("indexable")
    }

    /// The safety invariants every cover must hold: ordered, non-overlapping,
    /// each slices back to its own text, none over the byte cap.
    fn assert_cover_is_sound(src: &str, cs: &[Chunk]) {
        for pair in cs.windows(2) {
            assert!(
                pair[0].byte_range.end <= pair[1].byte_range.start,
                "ordered, non-overlapping: {:?} then {:?}",
                pair[0].byte_range,
                pair[1].byte_range
            );
        }
        for c in cs {
            assert_eq!(&src[c.byte_range.clone()], c.text, "slices back");
            assert!(c.byte_range.len() <= MAX_CHUNK_BYTES, "within the cap");
        }
    }

    #[test]
    fn each_declaration_is_its_own_chunk() {
        let src = "use std::io;\n\nfn alpha() {\n    a();\n}\n\nfn beta() {\n    b();\n}\n";
        let cs = chunks("lib.rs", src);
        assert_cover_is_sound(src, &cs);
        // Both functions appear as whole, standalone chunks.
        assert!(
            cs.iter()
                .any(|c| c.text.contains("fn alpha()") && c.text.contains("a();")),
            "alpha is one chunk: {cs:?}"
        );
        assert!(
            cs.iter()
                .any(|c| c.text.contains("fn beta()") && c.text.contains("b();")),
            "beta is one chunk"
        );
        // Neither chunk straddles both functions (the whole point of B4.4).
        assert!(
            !cs.iter()
                .any(|c| c.text.contains("fn alpha") && c.text.contains("fn beta")),
            "no chunk spans two functions: {cs:?}"
        );
    }

    #[test]
    fn a_declaration_carries_its_doc_comment_and_attributes() {
        let src =
            "/// A point.\n#[derive(Debug)]\npub struct Point {\n    x: i32,\n    y: i32,\n}\n";
        let cs = chunks("geom.rs", src);
        assert_cover_is_sound(src, &cs);
        let c = cs
            .iter()
            .find(|c| c.text.contains("struct Point"))
            .expect("the struct chunk");
        assert!(
            c.text.contains("/// A point."),
            "doc comment attached: {c:?}"
        );
        assert!(c.text.contains("#[derive(Debug)]"), "attribute attached");
    }

    #[test]
    fn an_oversized_class_is_opened_into_its_methods() {
        // A class whose body exceeds the cap: chunked by method, not as one blob.
        let mut src = String::from("class Big {\n");
        for i in 0..40 {
            src.push_str(&format!(
                "  method{i}() {{\n    // {}\n    return {i};\n  }}\n",
                "x".repeat(250)
            ));
        }
        src.push_str("}\n");
        let src = src.as_str();
        let cs = chunks("big.ts", src);
        assert_cover_is_sound(src, &cs);
        assert!(
            cs.len() > 5,
            "the oversized class is opened into many chunks: {}",
            cs.len()
        );
        assert!(
            cs.iter().any(|c| c.text.contains("method7()")),
            "a specific method is chunked"
        );
        assert!(
            !cs.iter()
                .any(|c| c.text.contains("method0()") && c.text.contains("method39()")),
            "no single chunk holds the whole class"
        );
    }

    #[test]
    fn a_namespace_is_opened_even_when_it_would_fit() {
        // A small C# namespace fits the cap whole — but emitting it whole would
        // put every type in the file into one vector, defeating the point.
        let src = "namespace Billing\n{\n    class Invoice\n    {\n        void Send() {}\n    }\n\n    class Receipt\n    {\n        void Print() {}\n    }\n}\n";
        let cs = chunks("Billing.cs", src);
        assert_cover_is_sound(src, &cs);
        assert!(
            !cs.iter()
                .any(|c| c.text.contains("class Invoice") && c.text.contains("class Receipt")),
            "the namespace is opened into its types: {cs:?}"
        );
        assert!(
            cs.iter().any(|c| c.text.contains("class Invoice")),
            "and each type is still chunked: {cs:?}"
        );
    }

    #[test]
    fn a_rust_mod_is_opened_into_its_items() {
        let src = "mod helpers {\n    fn alpha() {\n        a();\n    }\n\n    fn beta() {\n        b();\n    }\n}\n";
        let cs = chunks("lib.rs", src);
        assert_cover_is_sound(src, &cs);
        assert!(
            !cs.iter()
                .any(|c| c.text.contains("fn alpha") && c.text.contains("fn beta")),
            "the mod is opened, not emitted whole: {cs:?}"
        );
    }

    #[test]
    fn a_leaf_module_declaration_is_still_one_chunk() {
        // `mod foo;` has no members to open into — it stays a single chunk
        // rather than disappearing.
        let src = "mod alpha;\nmod beta;\n\nfn go() {}\n";
        let cs = chunks("lib.rs", src);
        assert_cover_is_sound(src, &cs);
        assert!(
            cs.iter().any(|c| c.text.contains("mod alpha;")),
            "leaf modules survive: {cs:?}"
        );
    }

    #[test]
    fn jsdoc_rides_with_its_function() {
        // The whole point of attaching doc comments: a query matching the prose
        // must land on the chunk that also holds the code.
        let src = "/** Charges the customer's saved card. */\nexport function charge() {\n  return 1;\n}\n\nexport function refund() {\n  return 2;\n}\n";
        let cs = chunks("billing.ts", src);
        assert_cover_is_sound(src, &cs);
        let c = cs
            .iter()
            .find(|c| c.text.contains("Charges the customer"))
            .expect("a chunk holds the JSDoc");
        assert!(
            c.text.contains("export function charge()"),
            "the JSDoc is in the same chunk as its function, not a separate one: {c:?}"
        );
        assert!(
            !c.text.contains("function refund"),
            "and it did not swallow the next function"
        );
    }

    #[test]
    fn an_anonymous_default_export_is_one_chunk() {
        let src =
            "import x from 'y';\n\nexport default function () {\n  const a = 1;\n  return a;\n}\n";
        let cs = chunks("App.tsx", src);
        assert_cover_is_sound(src, &cs);
        assert!(
            cs.iter()
                .any(|c| c.text.contains("export default function") && c.text.contains("return a")),
            "the anonymous default export is a whole chunk: {cs:?}"
        );
    }

    #[test]
    fn a_javascript_arrow_const_module_chunks_by_declaration() {
        // The shape most modern JS modules take. Until the outline recognized
        // function-valued bindings these produced no declarations at all, so the
        // whole file fell back to line windows despite having a grammar.
        let src = "import x from 'y';\n\n\
                   const alpha = () => {\n  return a();\n};\n\n\
                   export const beta = function () {\n  return b();\n};\n";
        let cs = chunks("mod.js", src);
        assert_cover_is_sound(src, &cs);
        assert_ne!(cs, line_window(src, 40, 10), "not the fallback");
        assert!(
            !cs.iter()
                .any(|c| c.text.contains("alpha") && c.text.contains("beta")),
            "each binding is its own chunk: {cs:?}"
        );
    }

    #[test]
    fn a_module_object_is_not_fragmented_by_its_properties() {
        // Object properties are symbols but not chunk boundaries: cutting at
        // them would strip each function of the `const api = {` that names it
        // and scatter one coherent object across three chunks.
        let src = "const api = {\n  send: () => {\n    post();\n  },\n  recv: () => {\n    get();\n  },\n};\n";
        for path in ["mod.ts", "mod.js"] {
            let cs = chunks(path, src);
            assert_cover_is_sound(src, &cs);
            assert!(
                cs.iter()
                    .any(|c| c.text.contains("const api") && c.text.contains("send")),
                "{path}: the binding stays with its members: {cs:?}"
            );
            assert!(
                !cs.iter().any(|c| c.text.trim() == "const api = {"),
                "{path}: no orphaned opening line: {cs:?}"
            );
        }
    }

    #[test]
    fn a_csharp_property_bag_chunks_by_member() {
        // The shape of most C# DTOs. Properties were not declarations before, so
        // a type made of them fell back to blind line windows despite the
        // grammar — the same failure the JS arrow-const module had.
        let src = "namespace Web;\n\n\
                   public class Order\n{\n\
                   \x20 /// <summary>The customer.</summary>\n\
                   \x20 [Required]\n\
                   \x20 public string Customer { get; set; }\n\
                   \x20 public decimal Total { get; set; }\n\
                   \x20 public event EventHandler Paid;\n\
                   }\n";
        let cs = chunks("Order.cs", src);
        assert_cover_is_sound(src, &cs);
        assert_ne!(cs, line_window(src, 40, 10), "not the fallback");
        // The XML doc and the attribute ride with the member they describe.
        let customer = cs
            .iter()
            .find(|c| c.text.contains("public string Customer"))
            .expect("the Customer chunk");
        assert!(
            customer.text.contains("<summary>The customer.</summary>")
                && customer.text.contains("[Required]"),
            "doc and attribute ride along: {:?}",
            customer.text
        );
        // The event keeps the statement that declares it, not just its name.
        assert!(
            cs.iter()
                .any(|c| c.text.contains("public event EventHandler Paid;")),
            "the event field is chunked whole: {cs:?}"
        );
    }

    #[test]
    fn overlapping_snapped_ranges_still_produce_a_sound_cover() {
        // Two expansions compose badly on purpose here: the trailing comment is
        // adjacent to `beta`, so trivia expansion pulls it into beta's range,
        // and line-snapping then stretches that range back to the start of the
        // line — which is alpha's line. beta's range therefore *overlaps*
        // alpha's. The cover clips each child to the running cursor; without
        // that clip these bytes would be emitted twice and embedded twice.
        let src = "fn alpha() {} // note about beta\nfn beta() {\n    b();\n}\n";
        let cs = chunks("lib.rs", src);
        assert_cover_is_sound(src, &cs);
        assert!(
            cs.iter().any(|c| c.text.contains("fn beta")),
            "beta is still chunked: {cs:?}"
        );
    }

    #[test]
    fn the_cover_stays_sound_across_awkward_sources() {
        // A net for the invariants under shapes that stress the range algebra:
        // same-line declarations, nesting, trivia, empty bodies, no trailing
        // newline, and unicode (byte offsets must stay on char boundaries).
        for (path, src) in [
            ("a.rs", "fn a() {} fn b() {}\n"),
            ("a.rs", "fn a() {}"),
            ("a.rs", "\n\n\n"),
            ("a.rs", "/// doc\nfn a() {}\n/// doc2\nfn b() {}"),
            ("a.ts", "class A { m() { function inner() {} } }\n"),
            (
                "a.py",
                "@deco\ndef f():\n    pass\n\n\nclass C:\n    def m(self):\n        pass\n",
            ),
            ("a.rs", "// ünïcödé ✓ comment\nfn ünïcödé() {}\n"),
            (
                "a.go",
                "package p\n\ntype (\n\tA struct{}\n\tB struct{}\n)\n",
            ),
            ("a.ts", "export default class {}\n"),
            // C#: file-scoped namespace, a preprocessor region between a doc
            // comment and its type, and a multi-declarator field.
            (
                "A.cs",
                "namespace Web;\n#region Api\n/// <summary>D.</summary>\npublic class A { public int X { get; set; } }\n#endregion\n",
            ),
            (
                "B.cs",
                "class B { public Func<int,int> P = x => x, Q = y => y; }\n",
            ),
        ] {
            let cs = chunks(path, src);
            assert_cover_is_sound(src, &cs);
        }
    }

    #[test]
    fn a_markdown_section_is_one_chunk_and_does_not_span_its_neighbour() {
        // The defect this exists to fix: a 40-line window holds the tail of one
        // topic and the head of the next, so its vector is the mean of both.
        let src = "# Doc\n\n## Storage\n\nThe store version pins the chunker scheme.\n\n\
                   ## Watching\n\nThe watcher debounces file events.\n";
        let cs = chunks("adr.md", src);
        assert_cover_is_sound(src, &cs);
        assert_ne!(cs, line_window(src, 40, 10), "not the fallback");
        let storage = cs
            .iter()
            .find(|c| c.text.contains("store version pins"))
            .expect("the Storage section is chunked");
        assert!(
            storage.text.contains("## Storage"),
            "a section carries its own heading: {:?}",
            storage.text
        );
        assert!(
            !storage.text.contains("Watching"),
            "and stops at the next heading: {:?}",
            storage.text
        );
    }

    #[test]
    fn a_hash_inside_a_fenced_block_is_not_a_heading() {
        // The case that makes a grammar worth linking: a scanner keying on `#`
        // at the start of a line cuts the shell block in half.
        let src = "# Doc\n\n## Install\n\n```sh\n# install it\nnpm i thing\n```\n\nDone.\n";
        let cs = chunks("readme.md", src);
        assert_cover_is_sound(src, &cs);
        let fenced = cs
            .iter()
            .find(|c| c.text.contains("npm i thing"))
            .expect("the fenced block is chunked");
        assert!(
            fenced.text.contains("# install it"),
            "the comment stays with the command it explains: {:?}",
            fenced.text
        );
    }

    #[test]
    fn a_section_with_subsections_is_opened_and_a_leaf_is_kept_whole() {
        // Same rule as `namespace`: an outline node is not a unit, a leaf is.
        let src = "# Title\n\nIntro.\n\n## Parent\n\nLead-in.\n\n\
                   ### Child one\n\nAlpha body.\n\n### Child two\n\nBeta body.\n";
        let cs = chunks("guide.md", src);
        assert_cover_is_sound(src, &cs);
        assert!(
            !cs.iter()
                .any(|c| c.text.contains("Alpha body") && c.text.contains("Beta body")),
            "the parent is opened into its children: {cs:?}"
        );
        let leaf = cs
            .iter()
            .find(|c| c.text.contains("Alpha body"))
            .expect("the leaf section is chunked");
        assert!(
            leaf.text.contains("### Child one"),
            "a leaf keeps its heading: {:?}",
            leaf.text
        );
    }

    #[test]
    fn a_setext_document_is_one_section_because_the_grammar_does_not_nest_them() {
        // A limitation worth pinning rather than hiding. The grammar wraps an
        // ATX heading and its body in a `section` that nests deeper sections;
        // it does not do that for setext, so a setext document is one flat
        // section holding every heading as a sibling.
        //
        // The result is still better than the fallback — the document becomes
        // one coherent chunk rather than overlapping 40-line windows — and
        // setext is rare. If that changes, the fix belongs in the grammar, not
        // in a hand-written `---` rule here: after a paragraph, `---` is
        // equally a thematic break, front matter, or a table rule.
        let src = "Title\n=====\n\nIntro.\n\nAlpha\n-----\n\nAlpha body.\n";
        let cs = chunks("old.md", src);
        assert_cover_is_sound(src, &cs);
        assert_eq!(cs.len(), 1, "one section covers the document: {cs:?}");
        assert!(cs[0].text.contains("Alpha body"), "and nothing is lost");
    }

    #[test]
    fn markdown_without_headings_falls_back_to_line_windows() {
        let src = "Just a paragraph.\n\nAnd another one.\n";
        assert_eq!(chunks("plain.md", src), line_window(src, 40, 10));
    }

    #[test]
    fn front_matter_and_awkward_markdown_still_cover_soundly() {
        for src in [
            "---\ntitle: x\ntags: [a]\n---\n\n# After front matter\n\nBody.\n",
            "# Only a heading\n",
            "## Starts deep\n\nBody.\n\n# Then shallow\n\nMore.\n",
            "# Unicode ünïcödé ✓\n\nBody with émoji 🎉.\n",
            "# No trailing newline\n\nBody.",
            "#NotAHeading\n\n# Real heading\n\nBody.\n",
            "# A\n\n~~~\n# fenced with tildes\n~~~\n\n## B\n\nb.\n",
            "\n\n\n",
        ] {
            let cs = chunks("awkward.md", src);
            assert_cover_is_sound(src, &cs);
        }
    }

    #[test]
    fn a_file_without_a_grammar_falls_back_to_line_windows() {
        let src = "$var = 1;\nfunction f() {}\n"; // .php — no linked grammar
        let cs = chunks("script.php", src);
        assert_eq!(cs, line_window(src, 40, 10), "identical to the fallback");
    }

    #[test]
    fn a_covered_language_with_no_declarations_falls_back() {
        let src = "x = 1\nprint(x)\n"; // python, no def/class
        let cs = chunks("run.py", src);
        assert_eq!(cs, line_window(src, 40, 10));
    }

    #[test]
    fn binary_and_non_utf8_are_not_indexed() {
        assert!(
            DeclarationChunker::with_filter(40, 10, &[], &[])
                .chunk("a.rs", b"fn a(){}\x00\x00")
                .is_none()
        );
    }

    #[test]
    fn the_scheme_names_these_boundaries_and_only_these() {
        let scheme = DeclarationChunker::with_filter(40, 10, &[], &[]).scheme();
        // Deliberate speed bump: this literal is the *only* thing that can tell
        // an existing store its chunks were cut by older rules, since freshness
        // is keyed on file content. If a change to this chunker made this fail,
        // that is the signal to bump the scheme, not to update the literal.
        assert_eq!(scheme, "decl-v5");
        // And it must never collide with another chunker's store identity.
        assert_ne!(
            scheme,
            scout_retrieval::LineWindowChunker::new(40, 10).scheme()
        );
    }

    fn admitted(path: &str) -> bool {
        DeclarationChunker::with_filter(40, 10, &[], &[])
            .chunk(path, b"fn a() {}\n")
            .is_some()
    }

    #[test]
    fn lockfiles_are_withdrawn_from_the_store() {
        for path in [
            "pnpm-lock.yaml",
            "package-lock.json",
            "yarn.lock",
            "Cargo.lock",
            "go.sum",
            "apps/web/pnpm-lock.yaml",
            "Gemfile.lock",
            "packages.lock.json",
        ] {
            assert!(!admitted(path), "{path} should emit no chunks");
        }
    }

    #[test]
    fn changelogs_remain_admitted_without_repository_configuration() {
        for path in [
            "CHANGELOG.md",
            "packages/client/changelog.md",
            "products/dotnet/glider/CHANGELOG.md",
            "products/dotnet/glider/src/Glider.Trace.Server/CHANGELOG.md",
        ] {
            assert!(admitted(path), "{path} should emit chunks by default");
            assert!(filtered(&[], &[]).admits(path));
            assert!(
                !is_generated(path),
                "a name does not prove generated source"
            );
        }
        for path in [
            "docs/changelog-design.md",
            "src/changelog.rs",
            "CHANGELOG.md.template",
            "docs/release-notes.md",
        ] {
            assert!(admitted(path), "{path} should remain available");
        }
    }

    #[test]
    #[ignore = "opt-in: set SCOUT_CHANGELOG_CORPUS to a repository"]
    fn measure_changelog_withdrawal_on_a_repository() {
        let root = std::env::var("SCOUT_CHANGELOG_CORPUS").expect("set SCOUT_CHANGELOG_CORPUS");
        let output = std::process::Command::new("git")
            .args(["-C", &root, "ls-files", "-z"])
            .output()
            .unwrap();
        assert!(output.status.success());
        let config = scout_core::config::ScoutConfig::load(
            &std::path::Path::new(&root).join(".glider/scout/config.toml"),
        )
        .unwrap();
        let baseline = filtered(&[], &[]);
        let candidate = DeclarationChunker::with_filter(
            40,
            10,
            &config.semantic.exclude,
            &config.semantic.include,
        );
        let mut count = 0;
        let mut total = 0;
        for path in std::str::from_utf8(&output.stdout).unwrap().split('\0') {
            if !baseline.admits(path) || candidate.admits(path) {
                continue;
            }
            let bytes = std::fs::read(std::path::Path::new(&root).join(path)).unwrap();
            let chunks = baseline.chunk(path, &bytes).unwrap().len();
            assert!(candidate.chunk(path, &bytes).is_none());
            println!("{path}: {chunks} -> 0 chunks");
            count += 1;
            total += chunks;
        }
        assert!(
            count > 0,
            "the configured filters must withdraw at least one tracked file"
        );
        println!("withdrawn files={count}, withdrawn chunks={total}");
    }

    #[test]
    fn minified_bundles_source_maps_and_generated_sources_are_withdrawn() {
        for path in [
            "dist/app.min.js",
            "dist/app.min.css",
            "dist/app.js.map",
            "Form.designer.cs",
            "Model.g.cs",
            "api.pb.go",
            "schema_pb2.py",
            "a.generated.ts",
            // The .NET SDK's build output — a lockfile in all but name.
            "local-publish/Initech.Orders.Api.deps.json",
            "bin/Release/net9.0/App.runtimeconfig.json",
        ] {
            assert!(!admitted(path), "{path} should emit no chunks");
        }
        // A hand-written file that merely mentions dependencies is not one.
        assert!(admitted("src/DepsJsonReader.cs"));
        assert!(admitted("src/config/deps.json"));
    }

    /// Package-manager payloads a repository committed. Post-#287 these reach
    /// the tier only when they are genuinely tracked — where the tree is
    /// gitignored, workspace membership drops it before the chunker sees it.
    #[test]
    fn committed_package_manager_payloads_are_withdrawn() {
        for path in [
            // Yarn Berry commits its own runtime; the 5.1 MB release bundle was
            // the single costliest file in the reporting repository's store.
            ".yarn/releases/yarn-1.22.22.cjs",
            ".yarn/releases/yarn-4.14.1.cjs",
            ".yarn/cache/lodash-npm-4.17.21-6382451519.zip",
            ".yarn/plugins/@yarnpkg/plugin-interactive-tools.cjs",
            ".yarn/unplugged/esbuild-npm-0.19.0/node_modules/esbuild/lib/main.js",
            ".yarn/sdks/typescript/lib/tsserver.js",
            "apps/web/.yarn/releases/yarn-3.6.0.cjs",
            ".pnp.cjs",
            ".pnp.loader.mjs",
            ".pnp.data.json",
            // Yarn 1's spelling, for a repository that never moved to Berry.
            ".pnp.js",
            // Older JS stores.
            "bower_components/jquery/dist/jquery.js",
            "jspm_packages/npm/react@18.2.0/index.js",
            // Python environments and generated distribution metadata.
            ".venv/lib/python3.12/site-packages/requests/api.py",
            "usr/lib/python3/dist-packages/yaml/parser.py",
            "__pypackages__/3.12/lib/click/core.py",
            "src/mypkg.egg-info/PKG-INFO",
            // The wheel-era spelling, and the one that appears outside any
            // environment directory: `pip install --target deps` writes it
            // straight into the repository.
            "deps/requests-2.31.0.dist-info/METADATA",
            "deps/urllib3-2.0.7.dist-info/RECORD",
            "vendor-py/click-8.1.7.dist-info/WHEEL",
            // Gradle's checked-in wrapper.
            "gradle/wrapper/gradle-wrapper.properties",
        ] {
            assert!(!admitted(path), "{path} should emit no chunks");
        }
    }

    /// The reported case: NuGet's restore tree, caught on its `<Id>.<Version>/`
    /// shape rather than on the folder called `packages`.
    #[test]
    fn restored_nuget_packages_are_withdrawn_without_touching_a_packages_source_dir() {
        for path in [
            // The four entries in issue #287's costliest-files table.
            "Initech/Packages/AWSSDK.SimpleSystemsManagement.3.7.102.6/lib/net45/AWSSDK.SimpleSystemsManagement.xml",
            "Initech/Packages/AWSSDK.SimpleSystemsManagement.3.7.102.6/lib/netstandard2.0/AWSSDK.SimpleSystemsManagement.dll",
            "packages/Newtonsoft.Json.13.0.1/lib/net45/Newtonsoft.Json.xml",
            "packages/Newtonsoft.Json.13.0.1-beta1/lib/net45/Newtonsoft.Json.xml",
            "packages/Serilog.2.12.0/build/Serilog.props",
            "packages/StyleCop.Analyzers.1.1.118/analyzers/dotnet/cs/StyleCop.Analyzers.dll",
            "packages/System.Memory.4.5.5/ref/netstandard2.0/System.Memory.xml",
            "packages/runtime.native.System.4.3.0/runtimes/unix/lib/netstandard1.1/x.dll",
            // The PackageReference layout, where NuGet splits the id from the
            // version into two segments. A one-segment test cannot see it: the
            // version opens with a digit and carries no id in front of it.
            ".nuget/packages/newtonsoft.json/13.0.3/lib/net8.0/Newtonsoft.Json.xml",
            "build/nuget-cache/serilog/2.12.0/lib/net6.0/Serilog.xml",
            "vendored/system.text.json/8.0.0-preview3/ref/net8.0/System.Text.Json.xml",
        ] {
            assert!(!admitted(path), "{path} should emit no chunks");
        }

        // The two-segment rule must not fire on ordinary nesting. In that form
        // the id may be any segment, so the version carries the whole burden of
        // telling a restored package from a versioned documentation folder.
        assert!(
            admitted("docs/1.0/lib/overview.md"),
            "two components is a folder version, not a NuGet SemVer"
        );
        assert!(admitted("api/v2/lib/client.ts"), "`v2` is not a version");
        assert!(
            admitted("schemas/user/13.0.3/example.json"),
            "no package layout directory below"
        );
        assert!(
            admitted("release/1.2.3/notes.md"),
            "a version directory alone is not a package"
        );

        // A package id may carry a numeric component of its own. Cutting the
        // segment at the *first* numeric part hands the version test a trailing
        // id fragment, which it rejects — so these stayed embedded.
        for path in [
            "packages/7-Zip.CommandLine.18.1.0/tools/7za.exe",
            "packages/Foo.7.Bar.1.0.0/lib/net45/Foo.dll",
            "packages/log4net.2.0.15/lib/net45/log4net.xml",
        ] {
            assert!(!admitted(path), "{path}: id with a numeric component");
        }

        // SemVer prerelease and build metadata carry dots and hyphens of their
        // own. Validating the dot-split component by component rejects real
        // published versions.
        for path in [
            "packages/Foo.1.0.0-alpha.beta/lib/net45/Foo.dll",
            "packages/Foo.1.0.0-alpha-beta/lib/net45/Foo.dll",
            "packages/Foo.1.0.0+build.5/lib/net45/Foo.dll",
            "cache/foo/1.0.0-alpha.beta/lib/net8.0/Foo.xml",
            "cache/foo/1.0.0-alpha-beta/lib/net8.0/Foo.xml",
        ] {
            assert!(!admitted(path), "{path}: full SemVer prerelease");
        }

        // The half of the rule that matters most: `packages/` is a real source
        // directory in this monorepo, and `Packages/` is one in every Unity
        // project. Neither may be withdrawn by the folder name alone.
        for path in [
            "packages/web/src/app.ts",
            "packages/shared-config/index.ts",
            "Packages/manifest.json",
            "Packages/com.unity.render-pipelines/Runtime/Camera.cs",
        ] {
            assert!(admitted(path), "{path} is hand-written source");
        }

        // A version-shaped segment without a package layout under it, and a
        // package layout without a version above it, are both ordinary code.
        assert!(admitted("src/Foo.Bar.3.7.102.6/notes.md"));
        assert!(admitted("src/lib/parser.rs"));
        assert!(admitted("tools/build/generate.py"));
        // A dotted directory carrying no version is not a package.
        assert!(admitted("src/My.Tool/lib/helper.cs"));
        // One version component is a filename shape, not a package directory.
        assert!(admitted("src/Foo.1/lib/helper.cs"));
    }

    /// Names the new rules must not swallow. Each is a real directory or file
    /// somebody writes by hand, and every false positive here is a file that
    /// silently stops answering prose questions.
    #[test]
    fn the_dependency_rules_do_not_reach_hand_written_code() {
        for path in [
            // `pods/` is deliberately absent from the list: lowercased, a
            // Kubernetes manifests directory is indistinguishable from
            // CocoaPods' `Pods/`.
            "deploy/pods/api-deployment.yaml",
            // `bin/` and `obj/` are ordinary names and stay admitted.
            "bin/release-notes.md",
            "src/obj/model.ts",
            // Elixir's `deps/` is too generic to claim.
            "deps/README.md",
            // Segment matches only: a substring is not a directory.
            "src/bower_components_loader.ts",
            "src/site_packages_report.py",
            "docs/gradle/wrapper-upgrade-guide.md",
            // `.yarn/` itself holds hand-editable config; only the generated
            // subdirectories are withdrawn.
            ".yarnrc.yml",
            // Code that talks *about* PnP is not PnP output.
            "src/pnp/resolver.ts",
        ] {
            assert!(
                admitted(path),
                "{path} is hand-written and must be embedded"
            );
        }
    }

    #[test]
    fn translation_catalogues_are_withdrawn_but_the_code_that_reads_them_is_not() {
        for path in [
            "apps/web/messages/fr.json",
            "messages/en.json",
            "src/locales/uk.json",
            "app/i18n/ru.json",
            "translations/de.json",
            "resources/lang/es.json",
            "messages/pt-BR.json",
            "src/locales/zh_Hans.json",
            // All three subtags, in both separator styles — the shape a
            // language-plus-remainder test lets through.
            "messages/zh-Hans-CN.json",
            "locales/sr_Latn_RS.json",
            "i18n/es-419.json",
            // The other layout: the locale names the directory.
            "locales/en/translation.json",
            "locales/sr-Latn-RS/translation.json",
            "po/de.po",
            "locale/messages.pot",
            "l10n/strings.xliff",
        ] {
            assert!(!admitted(path), "{path} should emit no chunks");
        }
        // The directory test is what keeps the machinery searchable: code that
        // performs translation is not a catalogue of translations.
        for path in [
            "src/i18n/format.ts",
            "src/lib/messages/store.ts",
            "apps/web/src/locales.ts",
            "src/i18n/config.json",
            // Reads as three subtags, but `v2` is neither a script nor a
            // region, so the shape test rejects it.
            "messages/api-v2-test.json",
        ] {
            assert!(admitted(path), "{path} should still be embedded");
        }
    }

    #[test]
    fn vendored_trees_are_withdrawn_at_any_depth() {
        assert!(!admitted("vendor/lib/thing.go"));
        assert!(!admitted("src/third_party/dep/a.rs"));
        assert!(!admitted("node_modules/pkg/index.js"));
        // ...but a path that merely *contains* the word is ordinary source.
        assert!(admitted("src/vendoring/rules.rs"));
        assert!(admitted("src/my_vendor_client.rs"));
    }

    fn filtered(exclude: &[&str], include: &[&str]) -> DeclarationChunker {
        let own = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        DeclarationChunker::with_filter(40, 10, &own(exclude), &own(include))
    }

    #[test]
    fn output_key_is_the_language_for_a_grammar_file_and_empty_otherwise() {
        // The embedding cache keys on this: a grammar file's chunk boundaries are
        // language-specific, so its vectors must not be shared across languages;
        // a file with no grammar falls to line windows (byte-only), so it shares
        // the empty key with every other line-windowed file regardless of
        // extension. Getting this wrong would serve mis-chunked vectors from cache.
        let c = DeclarationChunker::with_filter(40, 10, &[], &[]);
        assert_eq!(c.output_key("src/a.rs"), "rust");
        assert_eq!(c.output_key("app/b.ts"), "typescript");
        assert_eq!(c.output_key("README.md"), "markdown");
        // No linked grammar → line windows → the shared empty key.
        assert_eq!(c.output_key("notes.txt"), "");
        assert_eq!(c.output_key("data.bin"), "");
    }

    #[test]
    fn an_unconfigured_filter_leaves_the_store_version_untouched() {
        // The property that decides whether this feature costs every existing
        // user a full re-embed on upgrade. `filter_id` feeds the store version,
        // so it has to be *exactly* empty when nothing is configured — not a
        // hash of two empty lists, not a placeholder.
        assert_eq!(
            DeclarationChunker::with_filter(40, 10, &[], &[]).filter_id(),
            ""
        );
        assert_eq!(filtered(&[], &[]).filter_id(), "");
    }

    #[test]
    fn configuring_admission_re_versions_the_store_but_reordering_does_not() {
        // Which globs are set changes which files hold chunks, and no content
        // hash can see that — so the version must move. The *order* they were
        // written in changes nothing, so it must not.
        let none = filtered(&[], &[]).filter_id();
        let one = filtered(&["build/**"], &[]).filter_id();
        let two = filtered(&["build/**", "dist/**"], &[]).filter_id();
        let reordered = filtered(&["dist/**", "build/**"], &[]).filter_id();
        assert_ne!(one, none);
        assert_ne!(two, one);
        assert_eq!(two, reordered, "reordering the same globs keeps the store");
        // The two lists cannot be confused for one another.
        assert_ne!(
            filtered(&["a/**"], &[]).filter_id(),
            filtered(&[], &["a/**"]).filter_id()
        );
    }

    #[test]
    fn a_repository_can_withdraw_what_the_built_in_list_does_not_know() {
        // The case this exists for: three ecosystems in one session defeated the
        // built-in list, and each needed a scout release. A glob in config is
        // the remedy that does not.
        let c = filtered(&["local-publish/**", "**/*.snapshot.json"], &[]);
        let body = b"fn a() {}\n";
        assert!(!c.admits("local-publish/anything.json"));
        assert!(c.chunk("local-publish/anything.json", body).is_none());
        assert!(!c.admits("src/__tests__/api.snapshot.json"));
        assert!(c.admits("src/main.rs"), "everything else is untouched");
    }

    #[test]
    fn include_beats_both_exclude_and_the_built_in_list() {
        // A repository that vendors the code it actually works on, or generated
        // clients people genuinely ask about. If `include` did not beat the
        // built-in list it would only be advisory.
        let c = filtered(&["src/**"], &["vendor/our-fork/**", "src/keep.rs"]);
        let body = b"fn a() {}\n";
        assert!(
            c.admits("vendor/our-fork/lib.rs"),
            "beats the built-in vendored-tree withdrawal"
        );
        assert!(c.chunk("vendor/our-fork/lib.rs", body).is_some());
        assert!(c.admits("src/keep.rs"), "beats the configured exclude");
        assert!(!c.admits("src/other.rs"), "which still applies elsewhere");
    }

    #[test]
    fn an_unparseable_glob_does_not_take_the_tier_down() {
        // A typo in config must not stop semantic search. It still counts toward
        // the identity, so fixing it re-versions the store like any other edit.
        let c = filtered(&["[unclosed", "build/**"], &[]);
        assert!(!c.admits("build/out.js"), "the valid glob still applies");
        assert!(c.admits("src/main.rs"));
        assert_ne!(c.filter_id(), filtered(&["build/**"], &[]).filter_id());
    }

    #[test]
    fn ordinary_source_and_prose_stay_admitted() {
        for path in [
            "src/main.rs",
            "docs/adr/adr-006-scout-semantic-stack.md",
            "crates/scout-server/src/chunker.rs",
            "app/routes.ts",
            "README.md",
            // A lockfile name is only a lockfile as the whole file name.
            "src/yarn_lock_parser.rs",
        ] {
            assert!(admitted(path), "{path} should still be embedded");
        }
    }

    #[test]
    fn admits_carries_the_withdrawal_rule_before_the_file_is_read() {
        // The engine asks `admits` to decide whether to open a file at all, so
        // an `admits` that forgot the rule would send it to read and hash every
        // lockfile again — silently, since `chunk` would still withdraw them and
        // the store would look identical.
        //
        // `chunk` delegates to `admits`, which is what makes the two unable to
        // disagree; asserting that they agree therefore proves nothing. What
        // needs pinning is the rule itself, on the gate the engine consults.
        let c = DeclarationChunker::with_filter(40, 10, &[], &[]);
        let body = b"fn a() {}\n";
        for path in [
            "pnpm-lock.yaml",
            "apps/web/package-lock.json",
            "Cargo.lock",
            "go.sum",
            "Gemfile.lock",
            "vendor/lib/thing.go",
            "src/third_party/dep/a.rs",
            "node_modules/pkg/index.js",
            "dist/app.min.js",
            "dist/app.js.map",
            "Form.designer.cs",
            "Model.g.cs",
            "api.pb.go",
            "schema_pb2.py",
            "a.generated.ts",
        ] {
            assert!(!c.admits(path), "{path} must be refused before the read");
            assert!(c.chunk(path, body).is_none(), "{path} emits no chunks");
        }
        for path in [
            "src/main.rs",
            "README.md",
            "docs/adr/adr-006-scout-semantic-stack.md",
            "app/routes.ts",
            "src/yarn_lock_parser.rs",
            "src/vendoring/rules.rs",
            "src/my_vendor_client.rs",
        ] {
            assert!(c.admits(path), "{path} must reach the read");
            assert!(c.chunk(path, body).is_some(), "{path} is chunked");
        }
    }

    #[test]
    fn withdrawal_is_by_name_alone_regardless_of_content() {
        // The filter must not depend on parsing: a lockfile holding perfectly
        // valid prose is still withdrawn, so the decision is stable across runs
        // and cheap enough to make before reading the file's meaning.
        let big = "a coherent English sentence about authentication.\n".repeat(200);
        assert!(
            DeclarationChunker::with_filter(40, 10, &[], &[])
                .chunk("pnpm-lock.yaml", big.as_bytes())
                .is_none()
        );
    }
}
