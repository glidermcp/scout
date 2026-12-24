//! One-time embedding-model provisioning for the semantic tier.
//!
//! The semantic tier is opt-in, so this runs on the first start after it is
//! enabled: if the model is
//! missing, the bring-up thread calls [`ensure_model`], which downloads and
//! verifies it into `~/.glidermcp/models/<model>/`. It runs on the warmer thread,
//! not synchronously inside a tool call — but a `load{semantic:true}` can *start*
//! that warmer, so `load` is annotated `openWorldHint: true` (with `send_feedback`
//! the only tools that are). Query time remains fully offline.
//!
//! Two properties make the download trustworthy:
//!
//! - **The expected SHA-256 of every file is a compile-time constant**, so
//!   verification never trusts the server that served the bytes. That is
//!   strictly stronger than `install.sh`, which must fetch `SHA256SUMS` from the
//!   same host as the payload. It also means a moving ref would be poison — the
//!   manifest pins an immutable HuggingFace **revision**, never `main`.
//! - **Nothing lands until everything verifies.** Files stream into a staging
//!   directory and only move into place once all of them match. A partially
//!   downloaded model must never satisfy `model_files_present`, because
//!   `model.safetensors` is *mmap'd* at load — a truncated file would not be
//!   caught by the reader.
//!
//! Its own crate rather than a module of `scout-server` because the download is
//! reused: the `keep` knowledge server provisions the same embedding model into
//! the same shared `~/.glidermcp/models/`. It depends only on `scout-core` (the
//! model-location trio in [`scout_core::model`], plus `SemanticConfig` and
//! `canonical_dir`), `ureq`, and `sha2` — never on `scout-semantic` or
//! `scout-retrieval`, so a consumer gets the download without pulling in candle.

use scout_core::config::SemanticConfig;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, TryLockError};
use std::time::Duration;

/// One in-flight provisioning per model directory, process-wide. Two bring-up
/// threads — the `--semantic` startup one and a `load{semantic}` on another root
/// during the first-run download — would otherwise stage into the same
/// `.part-<pid>` directory at once and clobber each other. The second waits here,
/// then finds the model already present (`ensure_model` leads with that check) and
/// returns without re-downloading. Concurrent same-model downloads are pure waste
/// even when they do not collide, so serializing loses nothing.
static PROVISIONING: LazyLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// The per-directory provisioning lock, created on first use. Canonicalizes the
/// key (dunce, as startup does) so two aliases of one destination — different
/// casing on Windows, or a `..` segment — share a lock rather than racing on the
/// same staging directory. Falls back to the raw path when it cannot be resolved
/// (e.g. the model dir does not exist yet): an unresolvable directory fails
/// provisioning anyway, so a split key there is harmless.
fn provisioning_lock(dir: &Path) -> Arc<Mutex<()>> {
    let key = scout_core::root::canonical_dir(dir).unwrap_or_else(|_| dir.to_path_buf());
    let mut map = PROVISIONING.lock().unwrap_or_else(|e| e.into_inner());
    Arc::clone(map.entry(key).or_insert_with(|| Arc::new(Mutex::new(()))))
}

/// One required file: the name it must land under plus the exact bytes expected.
struct ModelFile {
    name: &'static str,
    sha256: &'static str,
    bytes: u64,
}

/// A model scout can provision: a HuggingFace repo at a **pinned revision**
/// (a moving ref would invalidate the baked hashes) and its required files.
struct ModelManifest {
    /// Matches `semantic.model` in config.
    name: &'static str,
    repo: &'static str,
    revision: &'static str,
    files: &'static [ModelFile],
}

/// Verified 2026-07-23 against the pinned revision: every hash is the SHA-256 of
/// the bytes HuggingFace actually serves. `model.safetensors` cross-checks
/// against its LFS oid, which HF reports as `X-Linked-ETag`.
///
/// Note the CDN redirect: `model.safetensors` 302s to a signed URL whose own
/// `etag` is an internal CAS hash, *not* the SHA-256 — one more reason the bytes
/// are hashed here rather than any header being believed.
const MANIFESTS: &[ModelManifest] = &[ModelManifest {
    name: "snowflake-arctic-embed-xs",
    repo: "Snowflake/snowflake-arctic-embed-xs",
    revision: "d8c86521100d3556476a063fc2342036d45c106f",
    files: &[
        ModelFile {
            name: "config.json",
            sha256: "d7d071046ab952af96b7abad788db7ab3fc997b465e1b9914ff39707092254ec",
            bytes: 737,
        },
        ModelFile {
            name: "tokenizer.json",
            sha256: "91f1def9b9391fdabe028cd3f3fcc4efd34e5d1f08c3bf2de513ebb5911a1854",
            bytes: 711_649,
        },
        ModelFile {
            name: "model.safetensors",
            sha256: "ee789e0b1d6ecbbd5ce37b474af556cc1a1319cee4417d9e3b11f82e90300706",
            bytes: 90_272_656,
        },
    ],
}];

const DEFAULT_BASE_URL: &str = "https://huggingface.co";

/// Where to fetch from. `SCOUT_MODEL_BASE_URL` redirects it at a local fixture
/// server for tests; plain HTTP additionally requires `SCOUT_ALLOW_HTTP=1` **and**
/// a loopback host — the same double gate `install.sh` uses, so the escape can
/// never send a real download over cleartext.
fn base_url() -> Result<String, String> {
    resolve_base_url(
        std::env::var("SCOUT_MODEL_BASE_URL").ok(),
        std::env::var("SCOUT_ALLOW_HTTP").as_deref() == Ok("1"),
    )
}

/// The policy, split out from the environment so it is testable without mutating
/// process-wide state (which would race across parallel tests).
fn resolve_base_url(override_url: Option<String>, allow_http: bool) -> Result<String, String> {
    let Some(base) = override_url else {
        return Ok(DEFAULT_BASE_URL.to_string());
    };
    let base = base.trim_end_matches('/').to_string();
    if base.starts_with("https://") {
        return Ok(base);
    }
    if allow_http && is_loopback_http(&base) {
        return Ok(base);
    }
    Err(format!(
        "SCOUT_MODEL_BASE_URL must be https, or a loopback http URL with SCOUT_ALLOW_HTTP=1; got {base}"
    ))
}

/// Whether `base` is cleartext HTTP to an actual loopback host.
///
/// Parses the authority rather than prefix-matching: `http://localhost.evil.com`
/// *starts with* `http://localhost` but is a real remote host, so a prefix test
/// would let a misspelled or injected override send the download over the wire
/// in the clear — exactly what this guard exists to prevent.
fn is_loopback_http(base: &str) -> bool {
    let Some(rest) = base.strip_prefix("http://") else {
        return false;
    };
    // Authority runs to the first '/' (or the whole rest); drop any :port,
    // taking care with the bracketed IPv6 form.
    let authority = rest.split('/').next().unwrap_or_default();
    let host = if let Some(v6) = authority.strip_prefix('[') {
        let Some((host, after)) = v6.split_once(']') else {
            return false;
        };
        // Only a port may follow the closing bracket — otherwise
        // `[::1].evil.com` would read as the loopback address.
        if !(after.is_empty() || after.starts_with(':')) {
            return false;
        }
        host
    } else {
        authority.split(':').next().unwrap_or_default()
    };
    matches!(host, "127.0.0.1" | "localhost" | "::1")
}

fn manifest_for(model: &str) -> Option<&'static ModelManifest> {
    MANIFESTS.iter().find(|m| m.name == model)
}

/// Human-readable size for notices ("~86 MiB").
fn mib(bytes: u64) -> u64 {
    bytes / (1024 * 1024)
}

/// Whether an existing cache is plausibly the model we expect.
///
/// `model_files_present` only checks that the three names exist, so an
/// interrupted copy or a cache from an older, buggier writer would be accepted
/// as provisioned and then fail to load on every start, forever, with no way to
/// self-repair. Comparing sizes catches truncation — the realistic corruption —
/// for the cost of three `metadata` calls, and a mismatch simply re-downloads
/// (which verifies in full). Re-hashing ~90 MB on every start would cost far
/// more than it buys, since altering a file to the exact byte length requires
/// local filesystem access that the checksums cannot defend against anyway.
///
/// Models scout cannot provision are the user's own: nothing to compare against,
/// so they are taken as-is.
fn cache_looks_complete(dir: &Path, model: &str) -> bool {
    let Some(manifest) = manifest_for(model) else {
        return true;
    };
    manifest
        .files
        .iter()
        .all(|f| std::fs::metadata(dir.join(f.name)).is_ok_and(|m| m.len() == f.bytes))
}

/// Ensure the configured model is on disk, downloading and verifying it if not.
///
/// Returns the directory the tier should load from. Total and non-panicking:
/// every failure is a message the caller surfaces as the tier's `reason`, and a
/// failed attempt leaves no partial model behind, so the next start retries
/// cleanly. `notify` receives progress lines (the caller decides where they go).
pub fn ensure_model(
    cfg: &SemanticConfig,
    notify: &dyn Fn(&str),
    cancelled: &dyn Fn() -> bool,
) -> Result<PathBuf, String> {
    let dir = scout_core::model::resolve_model_dir(cfg)
        .ok_or("no model directory: set semantic.model-path (no home directory found)")?;
    // Serialize provisioning of this model directory across the process. The
    // waiter is released to re-check presence below (it will not re-download), and
    // a stop signalled while it waits is honoured through `cancelled` rather than
    // parking indefinitely.
    let plock = provisioning_lock(&dir);
    let _provisioning = loop {
        match plock.try_lock() {
            Ok(guard) => break guard,
            Err(TryLockError::Poisoned(e)) => break e.into_inner(),
            Err(TryLockError::WouldBlock) => {
                if cancelled() {
                    return Err("cancelled while another warmer provisions the model".to_string());
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    };
    // Before the early return, not after: the steady state is "model already
    // present", which is exactly when an abandoned staging directory would sit
    // there forever with nothing ever looking at it again.
    sweep_abandoned_staging(&dir);
    if scout_core::model::model_files_present(&dir) && cache_looks_complete(&dir, &cfg.model) {
        return Ok(dir);
    }
    let manifest = manifest_for(&cfg.model).ok_or_else(|| {
        format!(
            "scout cannot provision '{}' (it can provision: {}); place the model yourself and \
             point semantic.model-path at it",
            cfg.model,
            MANIFESTS
                .iter()
                .map(|m| m.name)
                .collect::<Vec<_>>()
                .join(", ")
        )
    })?;
    let base = base_url()?;
    let total: u64 = manifest.files.iter().map(|f| f.bytes).sum();
    notify(&format!(
        "downloading the {} embedding model (~{} MiB) from {base} into {}. \
         This happens once per user; remove --semantic (or set \
         semantic.enabled = false) to skip it.",
        manifest.name,
        mib(total),
        dir.display()
    ));

    // Stage every file next to the destination, so a crash or a failed hash
    // never leaves something that looks like a usable model. The pid keeps two
    // scout processes provisioning the same model out of each other's way.
    let staging = staging_dir(&dir)?;
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir_all(&staging)
        .map_err(|e| format!("cannot create {}: {e}", staging.display()))?;

    let result = download_all(manifest, &base, &staging, notify, cancelled);
    if let Err(e) = result {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(e);
    }

    // Everything verified: move the files into place. Done per file rather than
    // by renaming the directory, because the destination may already exist (an
    // empty or half-populated dir) and blowing it away could delete a directory
    // the user pointed `model-path` at. A crash mid-move leaves the model
    // incomplete, which simply fails `model_files_present` and re-downloads.
    if let Err(e) = std::fs::create_dir_all(&dir) {
        // The download already staged verified files; a failure to create the
        // destination must not leak them until the hourly sweep, like every other
        // failure path above.
        let _ = std::fs::remove_dir_all(&staging);
        return Err(format!("cannot create {}: {e}", dir.display()));
    }
    for f in manifest.files {
        let from = staging.join(f.name);
        let to = dir.join(f.name);
        if let Err(e) = std::fs::rename(&from, &to) {
            // Another scout may have won the race and already installed it.
            if !to.is_file() {
                let _ = std::fs::remove_dir_all(&staging);
                return Err(format!("cannot install {}: {e}", to.display()));
            }
        }
    }
    let _ = std::fs::remove_dir_all(&staging);
    notify(&format!("model ready at {}", dir.display()));
    Ok(dir)
}

fn staging_dir(dir: &Path) -> Result<PathBuf, String> {
    let name = dir
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| format!("model directory has no name: {}", dir.display()))?;
    Ok(dir.with_file_name(format!("{name}.part-{}", std::process::id())))
}

/// How long an untouched staging directory must sit before it counts as
/// abandoned. Provisioning writes continuously and completes in minutes, so an
/// hour is far outside any live download while still bounding how long a corpse
/// survives.
const STAGING_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// Delete staging directories left behind by processes that died mid-download.
///
/// Every in-process failure path already removes its own staging directory, so
/// what accumulates here is the one case no handler can cover: the process was
/// **killed**. An MCP client restarting its server mid-provision does exactly
/// that, and because the directory is pid-named, every restart leaves a fresh
/// corpse rather than reusing one — 51 were observed in a single user's model
/// directory, all from one four-minute burst of restarts.
///
/// **Age decides, not liveness.** Testing whether a pid is still running is not
/// portable, and pids are recycled, so a live provision could be deleted by a
/// later process that happened to inherit its number. An mtime older than
/// [`STAGING_MAX_AGE`] cannot be an in-flight download regardless of who owns it.
///
/// Total and silent: a sweep failure is never worth failing provisioning over,
/// and a directory that vanishes underneath us (another scout sweeping the same
/// place) is the desired outcome, not an error.
fn sweep_abandoned_staging(dir: &Path) {
    let (Some(parent), Some(name)) = (dir.parent(), dir.file_name().and_then(|n| n.to_str()))
    else {
        return;
    };
    let prefix = format!("{name}.part-");
    let mine = std::process::id().to_string();
    let now = std::time::SystemTime::now();
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(entry_name) = entry.file_name().into_string() else {
            continue;
        };
        if !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let Ok(modified) = entry.metadata().and_then(|m| m.modified()) else {
            continue;
        };
        if is_abandoned_staging(&entry_name, &prefix, &mine, modified, now) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// The sweep's decision, separated from its I/O so it can be tested against
/// synthetic clocks rather than real file timestamps (setting a *directory's*
/// mtime is not portable — Windows needs backup semantics to open one at all).
fn is_abandoned_staging(
    entry_name: &str,
    prefix: &str,
    mine: &str,
    modified: std::time::SystemTime,
    now: std::time::SystemTime,
) -> bool {
    let Some(pid) = entry_name.strip_prefix(prefix) else {
        return false;
    };
    // The suffix must be a process id, not merely *something*. `staging_dir` always
    // builds it from `std::process::id()`, so anything else was created by someone
    // other than scout — a user's `…model.part-backup` sitting beside the model is
    // the obvious case, and recursively deleting it because its name happened to
    // share a prefix would be indefensible for a directory we do not own.
    if pid.is_empty() || !pid.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    // Our own is removed unconditionally just before staging is created; skipping
    // it here keeps this function safe to call at any point in the process' life.
    if pid == mine {
        return false;
    }
    now.duration_since(modified)
        .is_ok_and(|age| age > STAGING_MAX_AGE)
}

fn download_all(
    manifest: &ModelManifest,
    base: &str,
    staging: &Path,
    notify: &dyn Fn(&str),
    cancelled: &dyn Fn() -> bool,
) -> Result<(), String> {
    // No global timeout: a 90 MB body would trip it. Bound connect and the wait
    // for response headers, plus a deliberately generous ceiling on the body so
    // a socket that accepts but never delivers cannot hang forever (the
    // cancellation check below covers the ordinary shutdown case, but it only
    // runs when reads return).
    let agent: ureq::Agent = ureq::Agent::config_builder()
        // HTTP/1.0 peers can close after a complete response without a
        // Connection header. Do not race that close by reusing the socket.
        .max_idle_connections(0)
        .timeout_connect(Some(Duration::from_secs(20)))
        .timeout_recv_response(Some(Duration::from_secs(60)))
        // Bounded so a host that accepts and then stalls cannot hold the
        // download thread for half an hour. Shutdown no longer waits on this
        // thread either (SemanticWarmer::drop detaches after a short join),
        // but a stalled provision should still give up on its own rather than
        // sit there for the life of the process.
        .timeout_recv_body(Some(Duration::from_secs(5 * 60)))
        .build()
        .into();
    for f in manifest.files {
        if cancelled() {
            return Err("provisioning cancelled".to_string());
        }
        let url = format!(
            "{base}/{}/resolve/{}/{}",
            manifest.repo, manifest.revision, f.name
        );
        fetch_verified(&agent, &url, &staging.join(f.name), f, notify, cancelled)?;
    }
    Ok(())
}

/// Stream one file to disk, hashing as it goes, and keep it only if the digest
/// matches the baked constant.
fn fetch_verified(
    agent: &ureq::Agent,
    url: &str,
    dest: &Path,
    want: &ModelFile,
    notify: &dyn Fn(&str),
    cancelled: &dyn Fn() -> bool,
) -> Result<(), String> {
    let mut resp = agent
        .get(url)
        .call()
        .map_err(|e| format!("downloading {}: {e}", want.name))?;
    // Cap the body so a server cannot make us write an unbounded file. The
    // limit must be strictly ABOVE the expected size: ureq's LimitReader errors
    // as soon as its budget hits zero, so the final read that should report EOF
    // would fail on a body of exactly `bytes`. This is only a backstop anyway —
    // the exact length and the digest below are what actually decide.
    let mut reader = resp
        .body_mut()
        .with_config()
        .limit(want.bytes.saturating_add(1))
        .reader();
    let mut file =
        std::fs::File::create(dest).map_err(|e| format!("creating {}: {e}", dest.display()))?;

    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut written: u64 = 0;
    let mut next_notify = 25u64;
    loop {
        // Checked every buffer, not just between files: a 90 MB body is minutes
        // of work, and shutting the server down mid-download must not make
        // process exit wait for it to finish.
        if cancelled() {
            drop(file);
            let _ = std::fs::remove_file(dest);
            return Err("provisioning cancelled".to_string());
        }
        let n = reader
            .read(&mut buf)
            .map_err(|e| format!("reading {}: {e}", want.name))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        file.write_all(&buf[..n])
            .map_err(|e| format!("writing {}: {e}", dest.display()))?;
        written += n as u64;
        // Only worth reporting on the large file.
        if want.bytes > 8 * 1024 * 1024 {
            let pct = written * 100 / want.bytes;
            if pct >= next_notify {
                notify(&format!("  {} {pct}%", want.name));
                next_notify = pct + 25;
            }
        }
    }
    drop(file);

    // Truncation: ureq surfaces a short body as an error when Content-Length is
    // set, but check explicitly so a chunked/short response cannot slip through.
    if written != want.bytes {
        let _ = std::fs::remove_file(dest);
        return Err(format!(
            "{}: expected {} bytes, got {written}",
            want.name, want.bytes
        ));
    }
    let got = hex::encode(hasher.finalize());
    if got != want.sha256 {
        let _ = std::fs::remove_file(dest);
        return Err(format!(
            "{}: checksum mismatch (expected {}, got {got})",
            want.name, want.sha256
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ABC_HASH: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    fn accept_request(listener: &std::net::TcpListener) -> std::net::TcpStream {
        use std::io::Read;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut socket = loop {
            match listener.accept() {
                Ok((socket, _)) => break socket,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(std::time::Instant::now() < deadline, "request timed out");
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("accept failed: {error}"),
            }
        };
        socket.set_nonblocking(false).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        socket
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut headers = Vec::new();
        while !headers.ends_with(b"\r\n\r\n") {
            let mut byte = [0];
            assert_eq!(socket.read(&mut byte).unwrap(), 1);
            headers.push(byte[0]);
            assert!(headers.len() < 8192);
        }
        socket
    }

    #[test]
    fn model_downloads_do_not_reuse_http10_connections() {
        use std::io::{Read, Write};
        static FILES: [ModelFile; 3] = [
            ModelFile {
                name: "config.json",
                sha256: ABC_HASH,
                bytes: 3,
            },
            ModelFile {
                name: "tokenizer.json",
                sha256: ABC_HASH,
                bytes: 3,
            },
            ModelFile {
                name: "model.safetensors",
                sha256: ABC_HASH,
                bytes: 3,
            },
        ];
        let manifest = ModelManifest {
            name: "test",
            repo: "test",
            revision: "fixed",
            files: &FILES,
        };
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            for _ in 0..3 {
                let mut socket = accept_request(&listener);
                socket
                    .write_all(b"HTTP/1.0 200 OK\r\nContent-Length: 3\r\n\r\n")
                    .unwrap();
                socket.write_all(b"abc").unwrap();
                // Hold the peer open until the client closes or tries reuse.
                // A reused request deterministically fails the next download.
                let mut byte = [0];
                if socket.read(&mut byte).unwrap() != 0 {
                    return false;
                }
            }
            true
        });
        let directory = tempfile::tempdir().unwrap();
        let result = download_all(&manifest, &base, directory.path(), &|_| {}, &|| false);
        let separate_connections = server.join().unwrap();
        result.unwrap();
        assert!(separate_connections);
        for file in FILES.iter() {
            assert_eq!(
                std::fs::read(directory.path().join(file.name)).unwrap(),
                b"abc"
            );
        }
    }

    #[test]
    fn model_downloads_reject_truncated_and_wrong_hash_bodies() {
        use std::io::Write;
        let expected = ModelFile {
            name: "config.json",
            sha256: ABC_HASH,
            bytes: 3,
        };
        for body in [b"ab".as_slice(), b"abd".as_slice()] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let url = format!("http://{}/config.json", listener.local_addr().unwrap());
            let server = std::thread::spawn(move || {
                let mut socket = accept_request(&listener);
                socket
                    .write_all(b"HTTP/1.0 200 OK\r\nContent-Length: 3\r\n\r\n")
                    .unwrap();
                socket.write_all(body).unwrap();
            });
            let directory = tempfile::tempdir().unwrap();
            let result = fetch_verified(
                &ureq::Agent::new_with_defaults(),
                &url,
                &directory.path().join(expected.name),
                &expected,
                &|_| {},
                &|| false,
            );
            server.join().unwrap();
            let error = result.expect_err("invalid bytes must be rejected");
            if body.len() == 3 {
                assert!(error.contains("checksum mismatch"), "{error}");
            } else {
                assert!(error.contains("reading config.json"), "{error}");
            }
        }
    }

    /// Provisioning is serialized per model directory: two warmers of the same
    /// model share one lock (so only one downloads; the other waits and finds the
    /// model present), and different models do not block each other.
    #[test]
    fn provisioning_lock_is_shared_per_dir_and_mutually_exclusive() {
        let dir = PathBuf::from("/scout/models/arctic");
        let a = provisioning_lock(&dir);
        let b = provisioning_lock(&dir);
        assert!(Arc::ptr_eq(&a, &b), "same dir → one shared lock");
        let other = provisioning_lock(&PathBuf::from("/scout/models/other"));
        assert!(
            !Arc::ptr_eq(&a, &other),
            "a different model has its own lock"
        );
        // While one provisioning holds the lock, a second one cannot enter.
        let held = a.try_lock().expect("first acquires");
        assert!(b.try_lock().is_err(), "the second waits");
        drop(held);
        assert!(b.try_lock().is_ok(), "and proceeds once the first releases");
    }

    #[test]
    fn manifest_covers_exactly_the_files_the_tier_loads() {
        let m = manifest_for("snowflake-arctic-embed-xs").expect("default model is provisionable");
        let names: Vec<&str> = m.files.iter().map(|f| f.name).collect();
        assert_eq!(
            names,
            scout_core::model::MODEL_FILES.to_vec(),
            "the manifest must land exactly the files model_files_present gates on"
        );
        assert!(
            m.files.iter().all(|f| f.sha256.len() == 64),
            "hashes are full sha256 hex"
        );
        assert_ne!(
            m.revision, "main",
            "a moving ref would invalidate the hashes"
        );
    }

    #[test]
    fn an_unprovisionable_model_says_so_instead_of_downloading() {
        let cfg = SemanticConfig {
            enabled: true,
            model: "some-private-model".to_string(),
            model_path: Some(std::env::temp_dir().join("scout-nonexistent-model-dir")),
            ..Default::default()
        };
        let err = ensure_model(&cfg, &|_| {}, &|| false)
            .expect_err("unknown model cannot be provisioned");
        assert!(err.contains("cannot provision"), "{err}");
        assert!(
            err.contains("semantic.model-path"),
            "names the escape hatch: {err}"
        );
    }

    #[test]
    fn a_truncated_cache_is_not_mistaken_for_a_provisioned_model() {
        // The three names exist but the bytes are wrong — an interrupted copy.
        // Trusting the names would leave the server failing to load it on every
        // start with no way to repair itself.
        let dir = tempfile::tempdir().unwrap();
        for f in scout_core::model::MODEL_FILES {
            std::fs::write(dir.path().join(f), b"truncated").unwrap();
        }
        assert!(
            scout_core::model::model_files_present(dir.path()),
            "the names are all there"
        );
        assert!(
            !cache_looks_complete(dir.path(), "snowflake-arctic-embed-xs"),
            "but the sizes betray it, so it is re-provisioned"
        );
        // A model scout cannot provision is the user's own: nothing to compare.
        assert!(cache_looks_complete(dir.path(), "some-private-model"));
    }

    #[test]
    fn a_present_model_short_circuits_before_any_network_setup() {
        let dir = tempfile::tempdir().unwrap();
        for f in scout_core::model::MODEL_FILES {
            std::fs::write(dir.path().join(f), b"x").unwrap();
        }
        let cfg = SemanticConfig {
            enabled: true,
            // A model name scout could never provision: reaching the manifest
            // lookup (let alone the network) would fail, so returning the dir
            // proves the presence check short-circuits first.
            model: "not-a-provisionable-model".to_string(),
            model_path: Some(dir.path().to_path_buf()),
            ..Default::default()
        };
        assert_eq!(
            ensure_model(&cfg, &|_| {}, &|| false).expect("present model needs no download"),
            dir.path()
        );
    }

    #[test]
    fn http_base_url_is_refused_unless_loopback_and_opted_in() {
        // Guard the test-only escape: it must never allow cleartext to a real host.
        assert!(
            resolve_base_url(Some("http://example.com".into()), true).is_err(),
            "non-loopback http is refused even when opted in"
        );
        assert!(
            resolve_base_url(Some("http://127.0.0.1:9".into()), false).is_err(),
            "loopback http still requires the opt-in"
        );
        assert!(
            resolve_base_url(Some("http://127.0.0.1:9".into()), true).is_ok(),
            "loopback + opt-in is the test seam"
        );
        assert!(
            resolve_base_url(Some("https://example.com".into()), false).is_ok(),
            "https needs no opt-in"
        );
        // A host that merely *starts with* a loopback name is a real remote
        // host and must be refused, however the override was set.
        for impostor in [
            "http://localhost.evil.com",
            "http://localhost.evil.com/models",
            "http://127.0.0.1.evil.com/models",
            "http://[::1].evil.com",
        ] {
            assert!(
                resolve_base_url(Some(impostor.into()), true).is_err(),
                "{impostor} is not loopback"
            );
        }
        // Real loopback forms, with and without a port, still work.
        for ok in [
            "http://localhost:8931",
            "http://127.0.0.1",
            "http://127.0.0.1:8931/base",
            "http://[::1]:8931",
        ] {
            assert!(
                resolve_base_url(Some(ok.into()), true).is_ok(),
                "{ok} is loopback"
            );
        }
        assert_eq!(resolve_base_url(None, false).unwrap(), DEFAULT_BASE_URL);
        assert_eq!(
            resolve_base_url(Some("https://example.com/".into()), false).unwrap(),
            "https://example.com",
            "a trailing slash does not double up in the built URL"
        );
    }

    #[test]
    fn only_an_old_staging_dir_of_this_model_and_another_pid_is_abandoned() {
        let now = std::time::SystemTime::now();
        let old = now - STAGING_MAX_AGE * 2;
        let recent = now - STAGING_MAX_AGE / 2;
        let prefix = "some-model.part-";
        let mine = "4242";

        assert!(
            is_abandoned_staging("some-model.part-999", prefix, mine, old, now),
            "another process' hours-old staging dir is a corpse"
        );
        assert!(
            !is_abandoned_staging("some-model.part-999", prefix, mine, recent, now),
            "a recent staging dir may be a live download and must be spared"
        );
        assert!(
            !is_abandoned_staging("some-model.part-4242", prefix, mine, old, now),
            "our own staging dir is never swept here, however old"
        );
        assert!(
            !is_abandoned_staging("other-model.part-999", prefix, mine, old, now),
            "another model's staging dir is not ours to sweep"
        );
        assert!(
            !is_abandoned_staging("some-model", prefix, mine, old, now),
            "the model directory itself is never a sweep candidate"
        );
        // Scout's staging suffix is always a process id. Anything else is somebody
        // else's directory that merely shares the prefix, and deleting it would be
        // indefensible however old it is.
        for theirs in [
            "some-model.part-backup",
            "some-model.part-",
            "some-model.part-2026-07-01",
            "some-model.part-999a",
        ] {
            assert!(
                !is_abandoned_staging(theirs, prefix, mine, old, now),
                "{theirs} is not a scout staging directory"
            );
        }
        // A clock that moved backwards yields Err from duration_since; the safe
        // reading of "I cannot tell how old this is" is to leave it alone.
        assert!(
            !is_abandoned_staging(
                "some-model.part-999",
                prefix,
                mine,
                now + STAGING_MAX_AGE,
                now
            ),
            "a future mtime is not evidence of abandonment"
        );
    }

    #[test]
    fn the_sweep_spares_live_dirs_and_is_total_on_a_missing_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let model = tmp.path().join("some-model");
        let fresh = tmp.path().join("some-model.part-888888");
        std::fs::create_dir_all(&model).unwrap();
        std::fs::create_dir_all(&fresh).unwrap();

        sweep_abandoned_staging(&model);
        assert!(fresh.exists(), "a just-created staging dir is never swept");
        assert!(model.exists(), "the model itself is never touched");

        // No panic, no error: provisioning must never fail because of a sweep.
        sweep_abandoned_staging(&tmp.path().join("nothing-here").join("some-model"));
    }
}
