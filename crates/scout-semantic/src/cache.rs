//! Content-addressed embedding cache — the acceleration behind cheap semantic
//! re-loads.
//!
//! Embedding a large repository is a ~10-hour cold build (roadmap N4), and the
//! result is determined entirely by the file's bytes, the chunker, and the
//! model — never by the file's path or which workspace it sits in. So a fresh
//! git worktree, or a re-load of a root scout already embedded, recomputes
//! vectors it has produced before. This cache stores those vectors on disk keyed
//! by content, so the second build over the same content reads them in seconds.
//!
//! **Invariant: fail-open, always.** The cache is an accelerator, never a source
//! of truth. Every anomaly — a missing entry, a truncated or unparseable blob, a
//! stored chunk count that disagrees with a re-chunk, an unresolvable home dir, a
//! full disk — degrades to a miss and a fresh embed, and never returns an error.
//! A corrupt entry is simply overwritten by the write-through after the miss.
//!
//! **Shared and per-user.** Entries live under `~/.glidermcp/embed-cache/<ns>/`,
//! beside the shared model cache, not under any one workspace's `.glider/`. That
//! is what lets a worktree hit the main checkout's embeddings, and a self-hosted
//! CI runner keep its cache across jobs. The namespace `<ns>` pins `(model, dim,
//! chunker scheme)` — the things that change how bytes map to vectors — and
//! deliberately **excludes** the admission-filter id: that decides *which* files
//! embed, not how, so folding it in would split the cache across roots with
//! different exclude globs and lose the cross-root hits the cache exists for.
//!
//! Entries are keyed by `(content hash, chunker output-key)`. The output-key
//! (the resolved language, see [`scout_retrieval::Chunker::output_key`]) is what
//! keeps the same bytes seen under `.rs` and under `.go` in separate entries; a
//! second guard re-checks that the stored chunk count matches the re-chunk, so a
//! coincidental key collision still degrades to a miss rather than serving
//! vectors cut on the wrong boundaries.

use scout_retrieval::{content_hash, dequantize, quantize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

/// On-disk entry header magic + format version. Bump to invalidate every entry
/// (a format change; the namespace covers vector-space changes on its own).
/// `SEC2` added the body checksum.
const ENTRY_MAGIC: [u8; 4] = *b"SEC2";
const HEADER_LEN: usize = 20; // magic(4) + dim(4) + count(4) + checksum(8)

/// Enforce the cap from an incremental apply once this many entries have been
/// written since the last enforcement, so a long-lived server's watcher edits
/// cannot grow the cache unbounded between full reconciles, without paying a
/// whole-root walk on every single-file save.
const WRITES_BETWEEN_EVICTIONS: u64 = 128;

/// Only re-stamp an entry's mtime if it has not been touched within this window,
/// so a large load that hits thousands of entries does not do one metadata write
/// per file. Coarse LRU is enough — eviction only needs to tell a stale blob from
/// a live one, not order two reads a minute apart.
const TOUCH_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

/// The namespace directory name pinning every input that changes how bytes map to
/// vectors: the model (its name **and** a fingerprint of the actual weights, so a
/// custom `model-path` cannot collide with the built-in model of the same name),
/// the dimensionality, the chunker scheme, and the chunker's runtime window. The
/// admission filter is deliberately absent (see the module doc): it decides
/// *which* files embed, not how, so folding it in would split the cache across
/// roots with different exclude globs. Sanitized defensively — these are already
/// filesystem-safe, but a config-supplied model name is not guaranteed to be.
pub fn namespace(
    model_id: &str,
    model_fingerprint: &str,
    dim: usize,
    scheme: &str,
    chunk_window: &str,
) -> String {
    format!(
        "{}-{}-d{}-{}-{}",
        sanitize(model_id),
        sanitize(model_fingerprint),
        dim,
        sanitize(scheme),
        sanitize(chunk_window),
    )
}

/// A shared embedding cache: entries live in one namespace subdirectory, but the
/// disk cap is enforced across the whole per-user cache `root` (all namespaces),
/// so switching models or chunker settings cannot let each stale namespace keep
/// its own full cap.
pub struct EmbeddingCache {
    /// The per-user cache root (`~/.glidermcp/embed-cache/`), spanning every
    /// namespace — the unit the cap applies to.
    root: PathBuf,
    /// This engine's namespace subdirectory, where its entries are written.
    dir: PathBuf,
    dim: usize,
    /// Disk cap in bytes; `0` disables the cache entirely (every call is a miss
    /// and writes nothing).
    cap_bytes: u64,
    /// Entries written since the last eviction, for the incremental-apply throttle
    /// (see [`Self::enforce_cap_if_due`]).
    writes_since_eviction: AtomicU64,
    /// Distinguishes concurrent temp files this process writes without a clock or
    /// randomness (process id separates processes).
    seq: AtomicU64,
}

impl EmbeddingCache {
    /// Open (creating if absent) the cache. Entries go under `root/namespace`; the
    /// cap is enforced over all of `root`. Directory creation is best-effort: a
    /// failure leaves a cache whose reads miss and whose writes no-op, which is the
    /// fail-open contract, not an error.
    pub fn new(root: PathBuf, namespace: String, dim: usize, cap_bytes: u64) -> EmbeddingCache {
        let dir = root.join(namespace);
        if cap_bytes > 0 {
            let _ = std::fs::create_dir_all(&dir);
        }
        EmbeddingCache {
            root,
            dir,
            dim,
            cap_bytes,
            writes_since_eviction: AtomicU64::new(0),
            seq: AtomicU64::new(0),
        }
    }

    /// The cached vectors for a file, or `None` (a miss) if the cache is disabled,
    /// has no matching entry, or holds one that fails any validity check. On a hit
    /// the returned `f32` vectors dequantize the stored int8 losslessly, so the
    /// store record they produce is byte-identical to a fresh embed.
    ///
    /// `expected_count` is the number of chunks the caller just re-chunked; a
    /// stored entry whose count differs is treated as a miss (the second guard on
    /// top of the `(hash, output_key)` key).
    pub fn get(
        &self,
        hash: &[u8; 32],
        output_key: &str,
        expected_count: usize,
    ) -> Option<Vec<Vec<f32>>> {
        if self.cap_bytes == 0 {
            return None;
        }
        // Hit/miss are counted per build from the plans (see BuildReport), not on
        // this shared handle, so a concurrent apply cannot attribute its hits to
        // another build's report.
        let vectors = self.read_entry(hash, output_key, expected_count)?;
        self.touch(&self.entry_path(hash, output_key));
        Some(vectors)
    }

    fn read_entry(
        &self,
        hash: &[u8; 32],
        output_key: &str,
        expected_count: usize,
    ) -> Option<Vec<Vec<f32>>> {
        let path = self.entry_path(hash, output_key);
        // A missing file is a plain miss — nothing to clean up.
        let bytes = std::fs::read(&path).ok()?;
        if let Some(vectors) = decode_entry(&bytes, self.dim, expected_count) {
            return Some(vectors);
        }
        // The file exists but is unusable — corrupt, the wrong dim/count, or an
        // old entry format. Remove it so the write-through after this miss
        // replaces it; otherwise every later root re-embeds this content, and an
        // entry-format bump would leave the dead file disabling the key forever.
        let _ = std::fs::remove_file(&path);
        None
    }

    /// Write a file's vectors into the cache (write-through, once per file as it
    /// embeds, so an interrupted cold build keeps the hours it already spent).
    /// Best-effort and idempotent: an existing entry (content-addressed, so
    /// immutable) is left as is, and any write failure is swallowed.
    pub fn put(&self, hash: &[u8; 32], output_key: &str, vectors: &[Vec<f32>]) {
        if self.cap_bytes == 0 || vectors.is_empty() {
            return;
        }
        let path = self.entry_path(hash, output_key);
        // Content-addressed: an entry with this key already holds these vectors.
        if path.exists() {
            return;
        }
        // The body is the quantized vectors; hash it so a later same-length
        // corruption is caught on read rather than served (see `decode_entry`).
        let mut body = Vec::with_capacity(vectors.len() * self.dim);
        for v in vectors {
            // Never write a malformed entry: a wrong-width vector would read back
            // as corruption and always miss. Abandon the write instead.
            if v.len() != self.dim {
                return;
            }
            for q in quantize(v) {
                body.push(q as u8);
            }
        }
        let mut buf = Vec::with_capacity(HEADER_LEN + body.len());
        buf.extend_from_slice(&ENTRY_MAGIC);
        buf.extend_from_slice(&(self.dim as u32).to_le_bytes());
        buf.extend_from_slice(&(vectors.len() as u32).to_le_bytes());
        buf.extend_from_slice(&body_checksum(&body));
        buf.extend_from_slice(&body);
        self.write_atomic(&path, &buf);
        self.writes_since_eviction.fetch_add(1, Ordering::Relaxed);
    }

    /// Temp-then-rename so a reader never sees a half-written entry, and a
    /// concurrent writer of the same content loses the race harmlessly.
    fn write_atomic(&self, path: &Path, buf: &[u8]) {
        let Some(parent) = path.parent() else {
            return;
        };
        if std::fs::create_dir_all(parent).is_err() {
            return;
        }
        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        let tmp = parent.join(format!(".tmp-{}-{seq}", std::process::id()));
        if std::fs::write(&tmp, buf).is_err() {
            let _ = std::fs::remove_file(&tmp);
            return;
        }
        // Rename onto the target. On Windows a rename over an existing file
        // fails; that means another writer beat us to identical content, so drop
        // the temp and treat it as done. Any other failure is swallowed (the
        // cache stays a miss for that entry, which is safe).
        if std::fs::rename(&tmp, path).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    }

    /// Update an entry's mtime so eviction sees it as recently used. Coarse (only
    /// past [`TOUCH_INTERVAL`]) and best-effort: a failure just leaves the LRU
    /// ordering slightly staler, never an error, and never blocks the read.
    fn touch(&self, path: &Path) {
        if let Ok(meta) = std::fs::metadata(path)
            && let Ok(modified) = meta.modified()
            && modified
                .elapsed()
                .map(|e| e < TOUCH_INTERVAL)
                .unwrap_or(false)
        {
            return;
        }
        if let Ok(f) = std::fs::OpenOptions::new().write(true).open(path) {
            let _ = f.set_modified(SystemTime::now());
        }
    }

    /// Evict least-recently-used entries until the cache is within its cap. Run at
    /// build boundaries, not per file — it walks the whole cache **root**, every
    /// namespace, so the cap is a per-user total: switching models or chunker
    /// settings cannot leave each stale namespace holding its own full cap. A
    /// deletion that fails (an entry a concurrent reader holds open on Windows) is
    /// skipped and retried on the next pass; a reader that then hits an evicted
    /// entry simply misses.
    pub fn enforce_cap(&self) {
        if self.cap_bytes == 0 {
            return;
        }
        // Reset the incremental-apply counter now, so writes that land during the
        // walk count toward the next cycle rather than being lost.
        self.writes_since_eviction.store(0, Ordering::Relaxed);
        let mut entries: Vec<(PathBuf, u64, SystemTime)> = Vec::new();
        let mut total: u64 = 0;
        collect_entries(&self.root, &mut entries, &mut total);
        if total <= self.cap_bytes {
            return;
        }
        // Oldest first, across every namespace.
        entries.sort_by_key(|(_, _, mtime)| *mtime);
        for (path, size, _) in entries {
            if total <= self.cap_bytes {
                break;
            }
            if std::fs::remove_file(&path).is_ok() {
                total = total.saturating_sub(size);
            }
        }
    }

    /// Enforce the cap only when enough entries have been written since the last
    /// enforcement (see [`WRITES_BETWEEN_EVICTIONS`]). The incremental apply path
    /// calls this after every watcher edit, so the cache stays bounded between full
    /// reconciles without paying a whole-root walk on each single-file save.
    pub fn enforce_cap_if_due(&self) {
        if self.cap_bytes == 0 {
            return;
        }
        if self.writes_since_eviction.load(Ordering::Relaxed) >= WRITES_BETWEEN_EVICTIONS {
            self.enforce_cap();
        }
    }

    fn entry_path(&self, hash: &[u8; 32], output_key: &str) -> PathBuf {
        let hex = hex32(hash);
        // Empty output-key (byte-only chunking) shares one segment across
        // extensions; a language token is already filesystem-safe but sanitize
        // defensively.
        let key = if output_key.is_empty() {
            "line".to_string()
        } else {
            sanitize(output_key)
        };
        // Shard by the first byte so a namespace with hundreds of thousands of
        // entries does not put them all in one directory.
        self.dir.join(&hex[0..2]).join(format!("{hex}-{key}"))
    }
}

/// Parse and validate an entry blob, returning its dequantized vectors or `None`
/// if it is not a usable entry for this `dim` and `expected_count`. Total on any
/// input — the caller treats `None` as a miss (and removes the file).
fn decode_entry(bytes: &[u8], dim: usize, expected_count: usize) -> Option<Vec<Vec<f32>>> {
    // Header: magic, dim, count, checksum. Any shape it does not match is a miss.
    if bytes.len() < HEADER_LEN || bytes[0..4] != ENTRY_MAGIC {
        return None;
    }
    let stored_dim = u32::from_le_bytes(bytes[4..8].try_into().ok()?) as usize;
    let count = u32::from_le_bytes(bytes[8..12].try_into().ok()?) as usize;
    let checksum: [u8; 8] = bytes[12..20].try_into().ok()?;
    // The vector space must match, the count must match the re-chunk, and the body
    // must be exactly `count * dim` int8 values — a truncated or padded blob is
    // corruption.
    if stored_dim != dim || count != expected_count || bytes.len() != HEADER_LEN + count * dim {
        return None;
    }
    let body = &bytes[HEADER_LEN..];
    // Content integrity: a same-length in-place corruption (a bit flip) passes
    // every check above, so verify the body against its stored checksum. A
    // mismatch is a miss — the accelerator degrades, it never serves altered
    // vectors as a hit.
    if body_checksum(body) != checksum {
        return None;
    }
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let start = i * dim;
        let q: Vec<i8> = body[start..start + dim].iter().map(|&b| b as i8).collect();
        out.push(dequantize(&q));
    }
    Some(out)
}

/// An 8-byte checksum of an entry's body: the first eight bytes of its SHA-256.
/// Enough to catch storage corruption (the cache is an accelerator, not an
/// adversarial boundary — the entry is already keyed by the source content hash).
fn body_checksum(body: &[u8]) -> [u8; 8] {
    content_hash(body)[..8].try_into().expect("32-byte hash")
}

/// Collect every cache entry (recursively, so it spans all namespaces under the
/// root) as `(path, size, mtime)`, skipping in-flight temp files, and accumulate
/// the total size. Best-effort: an unreadable directory is skipped.
fn collect_entries(dir: &Path, out: &mut Vec<(PathBuf, u64, SystemTime)>, total: &mut u64) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_dir() {
            collect_entries(&entry.path(), out, total);
        } else if meta.is_file() {
            if entry.file_name().to_string_lossy().starts_with(".tmp-") {
                continue;
            }
            *total += meta.len();
            out.push((
                entry.path(),
                meta.len(),
                meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
            ));
        }
    }
}

fn hex32(hash: &[u8; 32]) -> String {
    let mut s = String::with_capacity(64);
    for b in hash {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hash(byte: u8) -> [u8; 32] {
        [byte; 32]
    }

    fn vecs(n: usize, dim: usize) -> Vec<Vec<f32>> {
        (0..n)
            .map(|i| (0..dim).map(|j| ((i + j) as f32 % 5.0) / 5.0).collect())
            .collect()
    }

    #[test]
    fn round_trips_a_hit_losslessly_after_quantization() {
        let dir = tempfile::tempdir().unwrap();
        let cache = EmbeddingCache::new(dir.path().to_path_buf(), "ns".to_string(), 8, 1 << 20);
        let v = vecs(3, 8);
        cache.put(&hash(1), "rust", &v);
        let got = cache.get(&hash(1), "rust", 3).expect("hit");
        // The hit is the dequantized store form: equal to quantize→dequantize of
        // the input, which is exactly what a fresh embed would store too.
        let expected: Vec<Vec<f32>> = v.iter().map(|x| dequantize(&quantize(x))).collect();
        assert_eq!(got, expected);
    }

    #[test]
    fn a_different_output_key_is_a_separate_entry() {
        let dir = tempfile::tempdir().unwrap();
        let cache = EmbeddingCache::new(dir.path().to_path_buf(), "ns".to_string(), 8, 1 << 20);
        cache.put(&hash(1), "rust", &vecs(3, 8));
        // Same content hash, different language → miss (would chunk differently).
        assert!(cache.get(&hash(1), "go", 3).is_none());
        assert!(cache.get(&hash(1), "rust", 3).is_some());
    }

    #[test]
    fn a_count_mismatch_is_a_miss() {
        let dir = tempfile::tempdir().unwrap();
        let cache = EmbeddingCache::new(dir.path().to_path_buf(), "ns".to_string(), 8, 1 << 20);
        cache.put(&hash(1), "rust", &vecs(3, 8));
        // The re-chunk produced a different number of chunks: refuse the entry.
        assert!(cache.get(&hash(1), "rust", 4).is_none());
    }

    #[test]
    fn a_truncated_entry_fails_open_to_a_miss() {
        let dir = tempfile::tempdir().unwrap();
        let cache = EmbeddingCache::new(dir.path().to_path_buf(), "ns".to_string(), 8, 1 << 20);
        cache.put(&hash(1), "rust", &vecs(3, 8));
        // Corrupt the stored blob.
        let path = cache.entry_path(&hash(1), "rust");
        let mut bytes = std::fs::read(&path).unwrap();
        bytes.truncate(bytes.len() - 5);
        std::fs::write(&path, &bytes).unwrap();
        assert!(cache.get(&hash(1), "rust", 3).is_none());
    }

    #[test]
    fn a_disabled_cache_never_reads_or_writes() {
        let dir = tempfile::tempdir().unwrap();
        let cache = EmbeddingCache::new(dir.path().to_path_buf(), "ns".to_string(), 8, 0);
        cache.put(&hash(1), "rust", &vecs(3, 8));
        assert!(cache.get(&hash(1), "rust", 3).is_none());
        // Nothing was written.
        assert!(!cache.entry_path(&hash(1), "rust").exists());
    }

    #[test]
    fn eviction_drops_oldest_until_within_cap() {
        let dir = tempfile::tempdir().unwrap();
        // One entry is 20 (header) + 3*8 = 44 bytes; cap at 100 keeps two.
        let cache = EmbeddingCache::new(dir.path().to_path_buf(), "ns".to_string(), 8, 100);
        for i in 0..4u8 {
            cache.put(&hash(i), "rust", &vecs(3, 8));
            // Space the mtimes so "oldest" is well defined; touch newer ones.
            let p = cache.entry_path(&hash(i), "rust");
            if let Ok(f) = std::fs::OpenOptions::new().write(true).open(&p) {
                let _ = f.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(i as u64));
            }
        }
        cache.enforce_cap();
        // The two newest survive; the two oldest are gone.
        assert!(!cache.entry_path(&hash(0), "rust").exists());
        assert!(!cache.entry_path(&hash(1), "rust").exists());
        assert!(cache.entry_path(&hash(2), "rust").exists());
        assert!(cache.entry_path(&hash(3), "rust").exists());
    }

    #[test]
    fn the_cap_is_enforced_across_all_namespaces() {
        // Switching models or chunker settings must not let each stale namespace
        // keep its own full cap: the cap is a per-user total over the whole root.
        let root = tempfile::tempdir().unwrap();
        // One entry is 44 bytes; cap 100 keeps two, across both namespaces.
        let a = EmbeddingCache::new(root.path().to_path_buf(), "model-a".to_string(), 8, 100);
        let b = EmbeddingCache::new(root.path().to_path_buf(), "model-b".to_string(), 8, 100);
        for i in 0..3u8 {
            a.put(&hash(i), "rust", &vecs(3, 8));
            let p = a.entry_path(&hash(i), "rust");
            let _ = std::fs::OpenOptions::new()
                .write(true)
                .open(&p)
                .map(|f| f.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(i as u64)));
        }
        for i in 3..5u8 {
            b.put(&hash(i), "rust", &vecs(3, 8));
            let p = b.entry_path(&hash(i), "rust");
            let _ = std::fs::OpenOptions::new()
                .write(true)
                .open(&p)
                .map(|f| f.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(i as u64)));
        }
        // Enforcing from either cache spans both namespaces (5 entries = 220 > 100).
        b.enforce_cap();
        // Only the two newest survive — both in namespace B — and the older
        // namespace A is trimmed even though the walk was triggered from B.
        assert!(!a.entry_path(&hash(0), "rust").exists());
        assert!(!a.entry_path(&hash(1), "rust").exists());
        assert!(!a.entry_path(&hash(2), "rust").exists());
        assert!(b.entry_path(&hash(3), "rust").exists());
        assert!(b.entry_path(&hash(4), "rust").exists());
    }

    #[test]
    fn namespace_separates_window_dim_and_model_weights() {
        let base = namespace("m", "fp", 8, "decl-v5", "s40o10");
        // A different chunk window, model weight fingerprint, or dim must not share.
        assert_ne!(base, namespace("m", "fp", 8, "decl-v5", "s80o10"));
        assert_ne!(base, namespace("m", "fp2", 8, "decl-v5", "s40o10"));
        assert_ne!(base, namespace("m", "fp", 16, "decl-v5", "s40o10"));
        // Identical inputs share (the cross-root hit the cache exists for).
        assert_eq!(base, namespace("m", "fp", 8, "decl-v5", "s40o10"));
    }

    #[test]
    fn a_same_length_body_corruption_is_caught_by_the_checksum() {
        let dir = tempfile::tempdir().unwrap();
        let cache = EmbeddingCache::new(dir.path().to_path_buf(), "ns".to_string(), 8, 1 << 20);
        cache.put(&hash(1), "rust", &vecs(3, 8));
        // Flip a byte in the body (past the header), preserving the length — the
        // magic, dim, count, and length checks all still pass.
        let path = cache.entry_path(&hash(1), "rust");
        let mut bytes = std::fs::read(&path).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xFF;
        std::fs::write(&path, &bytes).unwrap();
        // Only the body checksum catches it: a miss, never a corrupted hit.
        assert!(cache.get(&hash(1), "rust", 3).is_none());
    }

    #[test]
    fn an_invalid_entry_is_removed_so_the_write_through_replaces_it() {
        let dir = tempfile::tempdir().unwrap();
        let cache = EmbeddingCache::new(dir.path().to_path_buf(), "ns".to_string(), 8, 1 << 20);
        cache.put(&hash(1), "rust", &vecs(3, 8));
        // Corrupt the stored entry, then read it: the miss must also remove the
        // dead file, so a following write-through can replace it.
        let path = cache.entry_path(&hash(1), "rust");
        std::fs::write(&path, b"corrupt").unwrap();
        assert!(cache.get(&hash(1), "rust", 3).is_none());
        assert!(!path.exists(), "the invalid entry was removed on the miss");
        // The re-embed's write-through now lands, and the next read hits.
        cache.put(&hash(1), "rust", &vecs(3, 8));
        assert!(cache.get(&hash(1), "rust", 3).is_some());
    }
}
