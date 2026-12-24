//! Sibling compiler-server detection (`server_status.siblings`, federation
//! hints). A preference signal only: scout still answers for every language
//! (invariant 8); detection just names the precise upgrade in hints.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Siblings {
    pub glider: bool,
    pub tglider: bool,
}

fn on_path(names: &[&str], extra_dirs: &[PathBuf]) -> bool {
    let path_var = std::env::var_os("PATH").unwrap_or_default();
    let dirs = std::env::split_paths(&path_var).chain(extra_dirs.iter().cloned());
    for dir in dirs {
        for name in names {
            if dir.join(name).is_file() {
                return true;
            }
        }
    }
    false
}

/// Where a sibling might be installed, gathered from the environment.
///
/// Separated from the probing so tests can supply roots directly. Mutating
/// process environment variables to steer a probe is not safe under the test
/// harness, which runs tests in parallel by default, and `set_var` is unsafe
/// for exactly that reason.
#[derive(Debug, Default, Clone)]
pub struct NpmLocations {
    /// Every directory that may hold a tglider executable: `PATH` entries and
    /// npm global prefixes. `PATH` is captured here rather than read inside the
    /// probe so a test can describe a host with nothing installed - reading the
    /// real `PATH` mid-probe made the negative case fail on any machine that
    /// happens to have tglider.
    pub global_bin_dirs: Vec<PathBuf>,
    /// npm cache roots that may hold `_npx` package installs.
    pub cache_roots: Vec<PathBuf>,
    /// Workspace-local `node_modules/.bin` directories.
    pub local_bin_dirs: Vec<PathBuf>,
}

/// Reads an npm setting under both spellings.
///
/// npm accepts `NPM_CONFIG_CACHE` as well as `npm_config_cache`, so a machine
/// or CI job that sets the uppercase form points npx at a cache scout would
/// otherwise never look in.
fn npm_env(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .or_else(|| std::env::var_os(name.to_uppercase()))
        .map(PathBuf::from)
}

/// One setting from an npmrc file, or None if the file has no such key.
///
/// npmrc is ini-shaped: `key = value` per line, `#` or `;` comments, optional
/// quotes around the value. Section headers are ignored, which matches how npm
/// treats the keys read here.
fn npmrc_setting(file: &Path, key: &str) -> Option<PathBuf> {
    let text = std::fs::read_to_string(file).ok()?;
    // Last assignment wins, as in npm.
    let mut found = None;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty()
            || line.starts_with('#')
            || line.starts_with(';')
            || line.starts_with('[')
        {
            continue;
        }
        let Some((name, value)) = line.split_once('=') else {
            continue;
        };
        if !name.trim().eq_ignore_ascii_case(key) {
            continue;
        }
        let value = value.trim().trim_matches(['"', '\'']);
        if !value.is_empty() {
            found = Some(PathBuf::from(expand_variables(value)));
        }
    }
    found
}

/// An npm setting from the environment, else from the npmrc files npm reads.
///
/// Environment first, matching npm's own precedence, then the npmrc files.
/// Without this a cache or prefix configured only in an npmrc - which is how npm
/// documents it, and what `npm config get cache` reports - was invisible, so an
/// npx-installed sibling outside the default cache went undetected.
fn npm_setting(key: &str, workspace_root: Option<&Path>) -> Option<PathBuf> {
    if let Some(from_env) = npm_env(&format!("npm_config_{key}")) {
        return Some(from_env);
    }
    npm_setting_from_files(key, workspace_root)
}

/// The npmrc half of [`npm_setting`], with the environment left out.
///
/// Split out so a test can assert what the files say without the host's own
/// `NPM_CONFIG_*` deciding the answer: npm gives the environment precedence, so a
/// machine that sets `NPM_CONFIG_CACHE` would otherwise make a project-npmrc test
/// fail for being correct.
fn npm_setting_from_files(key: &str, workspace_root: Option<&Path>) -> Option<PathBuf> {
    // Project config, from the effective local prefix. npm walks up for it, and in a
    // workspace the .npmrc that counts sits at the monorepo root - the same reason
    // the binary probe walks ancestors.
    if let Some(root) = workspace_root {
        for directory in root.ancestors() {
            if let Some(value) = npmrc_setting(&directory.join(".npmrc"), key) {
                return Some(value);
            }
        }
    }

    // The user file, wherever it is configured to live.
    let user_config =
        npm_env("npm_config_userconfig").or_else(|| dirs::home_dir().map(|h| h.join(".npmrc")));
    if let Some(file) = user_config
        && let Some(value) = npmrc_setting(&file, key)
    {
        return Some(value);
    }

    // And the global file, which npm keeps under its own prefix.
    let global_config = npm_env("npm_config_globalconfig")
        .or_else(|| npm_env("npm_config_prefix").map(|p| p.join("etc").join("npmrc")));
    global_config.and_then(|file| npmrc_setting(&file, key))
}

/// Substitutes `${VAR}` from the environment, which npm documents for npmrc values.
///
/// `cache=${HOME}/.npm-packages` is the documented form, and taking it literally
/// built a path containing `${HOME}` that no cache on any machine matches.
fn expand_variables(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;

    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            // No closing brace: npm leaves the rest literal, so this does too.
            out.push_str(&rest[start..]);
            return out;
        };
        // An undefined variable expands to nothing, as in a shell - which leaves the
        // path obviously wrong rather than subtly so.
        if let Some(found) = std::env::var_os(&after[..end]) {
            out.push_str(&found.to_string_lossy());
        }
        rest = &after[end + 1..];
    }

    out.push_str(rest);
    out
}

impl NpmLocations {
    /// Gather the candidate locations for this machine and workspace.
    pub fn from_env(workspace_root: Option<&Path>) -> NpmLocations {
        // PATH first: an explicitly installed binary outranks a cached one.
        let path_var = std::env::var_os("PATH").unwrap_or_default();
        let mut global_bin_dirs: Vec<PathBuf> = std::env::split_paths(&path_var).collect();
        let mut cache_roots = Vec::new();
        let mut local_bin_dirs = Vec::new();

        // An explicit prefix wins. npm puts binaries directly in the prefix on
        // Windows and in `<prefix>/bin` elsewhere, so both are probed.
        if let Some(prefix) = npm_setting("prefix", workspace_root) {
            global_bin_dirs.push(prefix.join("bin"));
            global_bin_dirs.push(prefix);
        }
        if cfg!(windows) {
            if let Some(appdata) = std::env::var_os("APPDATA") {
                global_bin_dirs.push(PathBuf::from(appdata).join("npm"));
            }
        } else if let Some(home) = dirs::home_dir() {
            global_bin_dirs.push(home.join(".npm-global").join("bin"));
            global_bin_dirs.push(home.join(".local").join("bin"));
        }

        if let Some(cache) = npm_setting("cache", workspace_root) {
            cache_roots.push(cache);
        }
        if cfg!(windows)
            && let Some(local) = std::env::var_os("LOCALAPPDATA")
        {
            cache_roots.push(PathBuf::from(local).join("npm-cache"));
        }
        if let Some(home) = dirs::home_dir() {
            cache_roots.push(home.join(".npm"));
        }

        // `npx -y <pkg>` runs a workspace-local install directly and creates no
        // `_npx` cache entry, so a repository that depends on tglider is a
        // configured, runnable sibling that neither PATH nor the cache shows.
        //
        // Every ancestor, not just the root, because npm resolves a local binary
        // by walking up. In a workspace the dependency is hoisted to the
        // monorepo root, so a `--root` pointing at one package would otherwise
        // miss a tglider npx can run from there - the common layout, not an
        // edge case.
        if let Some(root) = workspace_root {
            for directory in root.ancestors() {
                local_bin_dirs.push(directory.join("node_modules").join(".bin"));
            }
        }

        NpmLocations {
            global_bin_dirs,
            cache_roots,
            local_bin_dirs,
        }
    }
}

/// True when an `npx`-resolved install of `package` sits in one of `cache_roots`.
///
/// `npx -y <package>` is the documented way to run these servers, and it puts
/// nothing on `PATH`. A `PATH` probe alone therefore reports a server that is
/// installed and in active use as absent - including scout itself, which its
/// own recommended `.mcp.json` entry launches exactly that way.
///
/// A cache entry proves the package is present and runnable, not that the MCP
/// client is configured to run it. That is the right side to err on: this is a
/// preference signal, so a false positive costs one unnecessary suggestion and
/// a false negative silently withholds the routing hint the caller needed.
pub fn in_npx_cache(cache_roots: &[PathBuf], package: &str) -> bool {
    for root in cache_roots {
        let Ok(entries) = std::fs::read_dir(root.join("_npx")) else {
            continue;
        };
        for entry in entries.flatten() {
            let package_dir = entry.path().join("node_modules").join(package);
            if package_dir.is_dir() && !release_expired(&package_dir) {
                return true;
            }
        }
    }
    false
}

/// Whether a cached package has passed the expiry date it ships with.
///
/// These servers refuse to start once expired - tglider prints the date and exits
/// 1 before the MCP handshake - so a stale cache entry is a directory, not an
/// installation. Counting it made scout recommend a sibling that cannot run, which
/// is worse than not naming one: the caller follows advice into a dead end.
///
/// Anything unreadable or unparseable counts as usable. This is a preference
/// signal, and refusing to name a working sibling because its metadata moved is
/// the more expensive mistake.
fn release_expired(package_dir: &Path) -> bool {
    let metadata = package_dir.join("dist").join("release-metadata.json");
    let Ok(text) = std::fs::read_to_string(&metadata) else {
        return false;
    };

    // Deliberately not a JSON dependency for one field: the value is an ISO-8601
    // date, and string comparison orders those correctly when both are UTC.
    let Some(expires_at) = json_string_field(&text, "expiresAt") else {
        return false;
    };
    if expires_at.is_empty() {
        // A development build carries no expiry.
        return false;
    }

    match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        Ok(since_epoch) => iso_utc_now(since_epoch.as_secs()) > expires_at,
        Err(_) => false,
    }
}

/// The value of a top-level `"key": "value"` string field, without a JSON parser.
fn json_string_field(text: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let after_key = &text[text.find(&needle)? + needle.len()..];
    let after_colon = &after_key[after_key.find(':')? + 1..];
    let start = after_colon.find('"')? + 1;
    let rest = &after_colon[start..];
    Some(rest[..rest.find('"')?].to_string())
}

/// `YYYY-MM-DDTHH:MM:SSZ` for a Unix timestamp, so it compares with an ISO date.
fn iso_utc_now(seconds: u64) -> String {
    // Civil-from-days (Howard Hinnant's algorithm), so no date dependency is
    // needed for one comparison.
    let days = (seconds / 86_400) as i64;
    let time_of_day = seconds % 86_400;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };

    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        time_of_day / 3_600,
        (time_of_day % 3_600) / 60,
        time_of_day % 60
    )
}

/// Whether tglider is reachable from any of the places npm can install it.
pub fn tglider_installed(locations: &NpmLocations) -> bool {
    const NAMES: [&str; 3] = ["tglider.cmd", "tglider.exe", "tglider"];
    // Only the directories in `locations` are probed. Nothing here reads the
    // environment, so the answer is a function of its input.
    locations
        .global_bin_dirs
        .iter()
        .chain(locations.local_bin_dirs.iter())
        .any(|dir| NAMES.iter().any(|name| dir.join(name).is_file()))
        || in_npx_cache(&locations.cache_roots, "tglider")
}

/// Detect once per process (probing is cheap but not free; the result cannot
/// change mid-session in any way scout should react to). Installing a sibling
/// mid-session therefore stays invisible until restart.
pub fn detect(workspace_root: &Path) -> Siblings {
    static CACHE: OnceLock<Siblings> = OnceLock::new();
    *CACHE.get_or_init(|| {
        let dotnet_tools = dirs::home_dir().map(|h| h.join(".dotnet").join("tools"));
        let extra: Vec<PathBuf> = dotnet_tools.into_iter().collect();
        let glider = on_path(&["glider.exe", "glider"], &extra);
        let tglider = tglider_installed(&NpmLocations::from_env(Some(workspace_root)));
        Siblings { glider, tglider }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An `npx`-installed sibling must be detected. `npx -y <package>` is the
    /// documented way to launch these servers and puts nothing on `PATH`, so a
    /// `PATH` probe alone reported an installed, in-use tglider as absent
    /// and the TypeScript/JavaScript routing hint never fired.
    ///
    /// Roots are passed in rather than steered through the environment: the
    /// test harness runs tests in parallel, so mutating process environment
    /// variables here would be unsound and could flake unrelated tests.
    #[test]
    fn npx_cache_install_counts_as_installed() {
        let temp = tempfile::tempdir().expect("temp dir");
        let cache = temp.path().join("npm-cache");
        let install = cache
            .join("_npx")
            .join("2f3a91c4b0d5e6f7")
            .join("node_modules")
            .join("tglider");
        std::fs::create_dir_all(&install).expect("create npx install");

        let roots = vec![cache];
        assert!(
            in_npx_cache(&roots, "tglider"),
            "an npx cache install must count as installed"
        );
        assert!(
            !in_npx_cache(&roots, "a-package-that-is-not-installed"),
            "an absent package must not be reported present"
        );

        let locations = NpmLocations {
            cache_roots: roots,
            ..Default::default()
        };
        assert!(tglider_installed(&locations));
    }

    /// `npx -y tglider` runs a workspace-local install directly and writes no
    /// `_npx` cache entry, so that install is invisible to both PATH and the
    /// cache probe even though it is the sibling the repository configured.
    #[test]
    fn a_workspace_local_install_counts_as_installed() {
        let temp = tempfile::tempdir().expect("temp dir");
        let bin = temp.path().join("node_modules").join(".bin");
        std::fs::create_dir_all(&bin).expect("create local bin");
        // One of the names npm writes, depending on platform.
        std::fs::write(
            bin.join("tglider"),
            "#!/usr/bin/env node
",
        )
        .expect("write shim");

        let locations = NpmLocations {
            local_bin_dirs: vec![bin],
            ..Default::default()
        };
        assert!(tglider_installed(&locations));

        // Default is empty, and the probe reads nothing else - so this is a host
        // with tglider nowhere, regardless of what the machine running the test
        // actually has on its PATH.
        assert!(
            !tglider_installed(&NpmLocations::default()),
            "no location at all must not report installed"
        );
    }

    /// npm accepts the uppercase spelling, and a machine or CI job that uses it
    /// points npx at a cache the lowercase-only lookup never scanned.
    #[test]
    fn npm_settings_are_read_under_both_spellings() {
        // Reading only - no mutation, so this is safe under the parallel harness.
        // Whichever spelling this machine happens to set, the reader agrees with it.
        let lower = std::env::var_os("npm_config_cache");
        let upper = std::env::var_os("NPM_CONFIG_CACHE");
        let resolved = npm_env("npm_config_cache");

        match (lower, upper) {
            (None, None) => assert!(resolved.is_none()),
            (Some(v), _) | (None, Some(v)) => {
                assert_eq!(resolved, Some(PathBuf::from(v)));
            }
        }
    }

    /// An explicit npm prefix must be probed, so the npm-installed sibling is
    /// not the only one without a fallback directory (glider gets ~/.dotnet/tools).
    #[test]
    fn an_explicit_npm_prefix_is_probed() {
        let temp = tempfile::tempdir().expect("temp dir");
        let prefix = temp.path().join("npm-prefix");
        let bin = prefix.join("bin");
        std::fs::create_dir_all(&bin).expect("create prefix bin");
        std::fs::write(
            bin.join("tglider"),
            "#!/usr/bin/env node
",
        )
        .expect("write shim");

        let locations = NpmLocations {
            // Both shapes npm uses: <prefix> on Windows, <prefix>/bin elsewhere.
            global_bin_dirs: vec![bin, prefix],
            ..Default::default()
        };
        assert!(tglider_installed(&locations));
    }

    #[test]
    fn a_hoisted_workspace_install_is_found_from_a_package_root() {
        let temp = tempfile::tempdir().unwrap();
        let monorepo = temp.path();
        let package = monorepo.join("packages").join("web");
        std::fs::create_dir_all(&package).unwrap();

        // Hoisted to the monorepo root, which is where npm installs it.
        let hoisted = monorepo.join("node_modules").join(".bin");
        std::fs::create_dir_all(&hoisted).unwrap();
        std::fs::write(
            hoisted.join("tglider"),
            "#!/bin/sh
",
        )
        .unwrap();

        // Only the local dirs `from_env` gathered, so a tglider that happens to
        // be on this machine's PATH cannot make the test pass on its own.
        let gathered = NpmLocations::from_env(Some(&package));
        let locations = NpmLocations {
            local_bin_dirs: gathered.local_bin_dirs,
            ..NpmLocations::default()
        };
        assert!(
            tglider_installed(&locations),
            "a hoisted install must be found from a package below it"
        );
    }

    /// npm takes `cache` and `prefix` from npmrc files, not only the
    /// environment. A cache configured that way - which is how npm documents
    /// it - left every npx install under it invisible.
    /// npm takes `cache` and `prefix` from npmrc files, not only the environment.
    /// A cache configured that way - which is how npm documents it - left every
    /// npx install under it invisible.
    ///
    /// Asserted through the files-only resolver: npm gives the environment
    /// precedence, so on a host that sets NPM_CONFIG_CACHE the full resolver
    /// correctly ignores this npmrc, and testing that path would fail the test for
    /// being right.
    #[test]
    fn a_cache_configured_only_in_a_project_npmrc_is_read() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let cache = root.join("custom-cache");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(
            root.join(".npmrc"),
            format!(
                "; a comment
cache = \"{}\"
",
                cache.display()
            ),
        )
        .unwrap();

        assert_eq!(npm_setting_from_files("cache", Some(root)), Some(cache));
    }

    /// npm resolves the project npmrc from the effective local prefix, which it
    /// finds by walking up. In a workspace the file that counts sits at the
    /// monorepo root, so a --root inside one package would otherwise miss it.
    #[test]
    fn a_workspace_root_npmrc_is_found_from_a_package_directory() {
        let temp = tempfile::tempdir().unwrap();
        let monorepo = temp.path();
        let package = monorepo.join("packages").join("web");
        std::fs::create_dir_all(&package).unwrap();
        let cache = monorepo.join("shared-cache");
        std::fs::write(
            monorepo.join(".npmrc"),
            format!(
                "cache={}
",
                cache.display()
            ),
        )
        .unwrap();

        assert_eq!(
            npm_setting_from_files("cache", Some(&package)),
            Some(cache),
            "the workspace root npmrc applies to a package below it"
        );
    }

    /// npm documents ${VAR} substitution in npmrc, and `cache=${HOME}/.npm-packages`
    /// is the documented example. Taken literally it built a path containing
    /// `${HOME}` that no cache on any machine matches.
    #[test]
    fn npmrc_values_expand_environment_variables() {
        // PATH is set on every platform this runs on, so it needs no mutation.
        let path = std::env::var("PATH").unwrap();
        assert_eq!(expand_variables("${PATH}"), path);
        assert_eq!(
            expand_variables("prefix/${PATH}/suffix"),
            format!("prefix/{path}/suffix")
        );

        // Undefined expands to nothing, as in a shell.
        assert_eq!(
            expand_variables("a/${SCOUT_DEFINITELY_UNSET_VAR}/b"),
            "a//b"
        );
        // An unterminated brace stays literal rather than eating the rest.
        assert_eq!(expand_variables("a/${UNTERMINATED"), "a/${UNTERMINATED");
        assert_eq!(expand_variables("nothing to do"), "nothing to do");
    }

    /// A cached package past its expiry is a directory, not an installation:
    /// tglider prints the date and exits 1 before the MCP handshake. Counting it
    /// made scout recommend a sibling that cannot run.
    #[test]
    fn an_expired_cache_entry_does_not_count_as_installed() {
        let temp = tempfile::tempdir().unwrap();
        let cache = temp.path();
        let package = cache
            .join("_npx")
            .join("abc123")
            .join("node_modules")
            .join("tglider");
        std::fs::create_dir_all(package.join("dist")).unwrap();

        let metadata = package.join("dist").join("release-metadata.json");
        let roots = vec![cache.to_path_buf()];

        std::fs::write(
            &metadata,
            r#"{"version":"1.0.0","expiresAt":"2000-01-01T00:00:00Z"}"#,
        )
        .unwrap();
        assert!(
            !in_npx_cache(&roots, "tglider"),
            "an expired entry must not be reported as installed"
        );

        std::fs::write(
            &metadata,
            r#"{"version":"1.0.0","expiresAt":"2999-01-01T00:00:00Z"}"#,
        )
        .unwrap();
        assert!(in_npx_cache(&roots, "tglider"), "an unexpired entry counts");

        // A development build carries no expiry, and unreadable metadata must not
        // hide a working install either.
        std::fs::write(&metadata, r#"{"version":"0.1.0","expiresAt":""}"#).unwrap();
        assert!(in_npx_cache(&roots, "tglider"));
        std::fs::remove_file(&metadata).unwrap();
        assert!(in_npx_cache(&roots, "tglider"));
    }

    #[test]
    fn npmrc_parsing_takes_the_last_assignment_and_ignores_noise() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join(".npmrc");
        std::fs::write(
            &file,
            "# comment
; another
[scope]
registry=https://example.invalid
cache=/first
cache='/second'
",
        )
        .unwrap();

        assert_eq!(
            npmrc_setting(&file, "cache"),
            Some(PathBuf::from("/second"))
        );
        assert_eq!(npmrc_setting(&file, "prefix"), None);
    }
}
