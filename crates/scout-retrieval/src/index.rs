//! A flat cosine vector index over int8-quantized, L2-normalized embeddings.
//!
//! Generic over the payload `P`. Consumers share retrieval machinery, but each
//! consumer owns its canonical data and the lifecycle of its disposable index.
//! v1 is brute-force: a single repo is a few-thousand vectors, an integer dot
//! over all of them is a few ms, and no ANN structure/dependency is justified
//! (adr-006). The index is keyed by a caller-supplied `id`; each record also
//! carries a content hash so an unchanged input skips re-embedding.
//!
//! Quantization is exact-scale because inputs are L2-normalized: every value is
//! in [-1, 1], so `i8 = round(v * 127)` and `cos(a,b) ≈ dot_i32(a,b) / 127²`.

use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::Write;
use std::path::Path;

/// The on-disk file inside the store directory.
const STORE_FILE: &str = "store.bin";
/// Fixed quantization scale (see module docs): normalized values → int8.
const SCALE: f32 = 127.0;

/// SHA-256 of `bytes` — the content hash consumers key freshness on.
pub fn content_hash(bytes: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(bytes);
    h.finalize().into()
}

/// Hash bounded blocks and stop before publishing an incomplete digest.
pub fn content_hash_cancelled(bytes: &[u8], cancel: &dyn Fn() -> bool) -> Result<[u8; 32]> {
    let mut hash = Sha256::new();
    for block in bytes.chunks(8192) {
        crate::check_cancelled(cancel)?;
        hash.update(block);
    }
    crate::check_cancelled(cancel)?;
    Ok(hash.finalize().into())
}

/// A vector store: upsert by id, delete, and top-k cosine search. Persistence
/// (`save`/`open`) lives on the concrete [`FlatIndex`] since it bounds `P`.
pub trait VectorIndex<P> {
    /// Insert or replace the record for `id`. `vector` must be L2-normalized
    /// (the embedder guarantees this) and match the index's dimension —
    /// otherwise `Err(Error::Dim)`, so a wrong-sized vector is never silently
    /// stored (an always-on check, unlike a release-stripped `debug_assert`).
    fn upsert(&mut self, id: String, vector: &[f32], hash: [u8; 32], payload: P) -> Result<()>;
    /// Whether `id` is present with exactly `hash` — the skip-if-unchanged gate.
    fn is_fresh(&self, id: &str, hash: &[u8; 32]) -> bool;
    /// Remove the records for these ids (absent ids are ignored).
    fn delete(&mut self, ids: &[String]);
    /// Top-`k` records by cosine similarity to `query`, highest first.
    /// `Err(Error::Dim)` if `query` is the wrong dimension.
    fn search(&self, query: &[f32], k: usize) -> Result<Vec<(f32, &P)>>;
    fn len(&self) -> usize;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[derive(Serialize, Deserialize)]
struct Record<P> {
    id: String,
    hash: [u8; 32],
    qvec: Vec<i8>,
    payload: P,
}

pub struct FlatIndex<P> {
    dim: usize,
    version: String,
    records: Vec<Record<P>>,
    by_id: HashMap<String, usize>,
}

impl<P> FlatIndex<P> {
    /// `version` identifies the embedding model + config this index is built
    /// for (e.g. `"arctic-embed-xs:384"`). It is persisted; a consumer compares
    /// [`version`](Self::version) on open and rebuilds on mismatch — content
    /// hashes alone do not catch a model swap (same content, new vector space).
    pub fn new(dim: usize, version: impl Into<String>) -> Self {
        FlatIndex {
            dim,
            version: version.into(),
            records: Vec::new(),
            by_id: HashMap::new(),
        }
    }

    pub fn dim(&self) -> usize {
        self.dim
    }

    /// The model/config identity this index was built with (see [`new`](Self::new)).
    pub fn version(&self) -> &str {
        &self.version
    }

    /// `(id, content-hash, payload)` for every record, in insertion order.
    /// Consumers can reconstruct index metadata after [`open`](Self::open).
    /// This index does not own canonical Keep knowledge. Keep rebuilds its
    /// lexical index from the committed records in its separate database.
    pub fn entries(&self) -> impl Iterator<Item = (&str, &[u8; 32], &P)> + '_ {
        self.records
            .iter()
            .map(|r| (r.id.as_str(), &r.hash, &r.payload))
    }

    /// Unpaged dense scores with local IDs for coordinator fusion.
    pub fn query_snapshot(
        &self,
        query: &[f32],
        keeps: impl Fn(&P) -> bool,
    ) -> Result<Vec<(String, f32, P)>>
    where
        P: Clone,
    {
        self.query_snapshot_cancelled(query, keeps, &|| false)
    }

    pub fn query_snapshot_cancelled(
        &self,
        query: &[f32],
        keeps: impl Fn(&P) -> bool,
        cancel: &dyn Fn() -> bool,
    ) -> Result<Vec<(String, f32, P)>>
    where
        P: Clone,
    {
        crate::check_cancelled(cancel)?;
        if query.len() != self.dim {
            return Err(Error::Dim {
                expected: self.dim,
                got: query.len(),
            });
        }
        let query = quantize(query);
        let mut scores = Vec::new();
        for record in &self.records {
            crate::check_cancelled(cancel)?;
            if keeps(&record.payload) {
                crate::check_cancelled(cancel)?;
                scores.push((
                    record.id.clone(),
                    dot_i32(&query, &record.qvec) as f32 / (SCALE * SCALE),
                    record.payload.clone(),
                ));
            }
        }
        crate::check_cancelled(cancel)?;
        Ok(scores)
    }

    fn rebuild_index(&mut self) {
        self.by_id = self
            .records
            .iter()
            .enumerate()
            .map(|(i, r)| (r.id.clone(), i))
            .collect();
    }
}

/// Int8 quantization of an L2-normalized f32 embedding — the on-disk form of
/// every stored vector. Exposed so an embedding cache stores exactly what the
/// index would and [`dequantize`] round-trips it losslessly.
pub fn quantize(v: &[f32]) -> Vec<i8> {
    v.iter()
        .map(|&x| (x * SCALE).round().clamp(-SCALE, SCALE) as i8)
        .collect()
}

/// Inverse of [`quantize`]. For any `q` a prior `quantize` produced,
/// `quantize(dequantize(q)) == q`: `SCALE/SCALE == 1` and `round` snaps the
/// integer back, so a vector that round-trips through a cache lands in the store
/// byte-identical to one embedded fresh.
pub fn dequantize(q: &[i8]) -> Vec<f32> {
    q.iter().map(|&x| x as f32 / SCALE).collect()
}

/// Integer dot product of two equal-length int8 vectors.
fn dot_i32(a: &[i8], b: &[i8]) -> i32 {
    a.iter().zip(b).map(|(&x, &y)| x as i32 * y as i32).sum()
}

impl<P> VectorIndex<P> for FlatIndex<P> {
    fn upsert(&mut self, id: String, vector: &[f32], hash: [u8; 32], payload: P) -> Result<()> {
        if vector.len() != self.dim {
            return Err(Error::Dim {
                expected: self.dim,
                got: vector.len(),
            });
        }
        let qvec = quantize(vector);
        let record = Record {
            id: id.clone(),
            hash,
            qvec,
            payload,
        };
        match self.by_id.get(&id) {
            Some(&i) => self.records[i] = record,
            None => {
                self.by_id.insert(id, self.records.len());
                self.records.push(record);
            }
        }
        Ok(())
    }

    fn is_fresh(&self, id: &str, hash: &[u8; 32]) -> bool {
        self.by_id
            .get(id)
            .is_some_and(|&i| &self.records[i].hash == hash)
    }

    fn delete(&mut self, ids: &[String]) {
        if ids.is_empty() {
            return;
        }
        let drop: std::collections::HashSet<&String> = ids.iter().collect();
        let before = self.records.len();
        self.records.retain(|r| !drop.contains(&r.id));
        if self.records.len() != before {
            self.rebuild_index();
        }
    }

    fn search(&self, query: &[f32], k: usize) -> Result<Vec<(f32, &P)>> {
        if query.len() != self.dim {
            return Err(Error::Dim {
                expected: self.dim,
                got: query.len(),
            });
        }
        if k == 0 || self.records.is_empty() {
            return Ok(Vec::new());
        }
        let q = quantize(query);
        let mut scored: Vec<(f32, usize)> = self
            .records
            .iter()
            .enumerate()
            .map(|(i, r)| (dot_i32(&q, &r.qvec) as f32 / (SCALE * SCALE), i))
            .collect();
        scored.sort_by(|a, b| b.0.total_cmp(&a.0));
        scored.truncate(k);
        Ok(scored
            .into_iter()
            .map(|(s, i)| (s, &self.records[i].payload))
            .collect())
    }

    fn len(&self) -> usize {
        self.records.len()
    }
}

#[derive(Serialize)]
struct PersistedRef<'a, P> {
    dim: usize,
    version: &'a str,
    records: &'a [Record<P>],
}

#[derive(Deserialize)]
struct PersistedOwned<P> {
    dim: usize,
    version: String,
    records: Vec<Record<P>>,
}

impl<P: Serialize> FlatIndex<P> {
    /// Write the store to `dir/store.bin` (creating `dir`). The int8 vectors
    /// make this the compact on-disk artifact adr-006 specifies.
    pub fn save(&self, dir: &Path) -> Result<()> {
        std::fs::create_dir_all(dir)?;
        let view = PersistedRef {
            dim: self.dim,
            version: &self.version,
            records: &self.records,
        };
        let bytes = bincode::serialize(&view).map_err(|e| Error::Decode(e.to_string()))?;
        // Write to a temp sibling then rename onto the store, so a crash
        // mid-write never leaves a half-written file. `fs::rename` replaces an
        // existing destination on every platform scout ships (incl. Windows,
        // where std maps it to a replace-if-exists move).
        //
        // The temp file must be private to this writer, because the destination is
        // a *shared* path: nothing stops two scout processes from being pointed at
        // one workspace, and with a shared temp name their writes interleave in the
        // same file — A truncates and starts writing, B truncates underneath it,
        // A renames whatever bytes are there onto `store.bin`. That store then
        // fails `open`'s dim check (or bincode outright), so the next start
        // discards it and re-embeds the entire repository.
        //
        // Privacy is established by *exclusive creation*, not by a name assumed to
        // be unique. A pid alone is not: two containers mounting the same workspace
        // commonly both run the writer as pid 1, so a pid-named temp collides
        // exactly where the shared-workspace hazard is real. `create_new` fails if
        // the path exists, so the writer that gets the handle provably owns it.
        let (tmp, mut file) = create_exclusive_temp(dir)?;
        let write_then_rename = || -> Result<()> {
            file.write_all(&bytes)?;
            file.sync_all()?;
            drop(file);
            std::fs::rename(&tmp, dir.join(STORE_FILE))?;
            Ok(())
        };
        let result = write_then_rename();
        if result.is_err() {
            // A failed rename would otherwise leave our temp file behind for good.
            let _ = std::fs::remove_file(&tmp);
        }
        result
    }
}

/// Create a temp file inside `dir` that no other writer can hold, and return it
/// with its path. Shared with [`crate::sparse`], which persists beside this store
/// and faces the identical two-writers-one-workspace hazard. The pid is kept in the name only as a debugging aid — the
/// counter and the exclusive create are what make it unique.
pub(crate) fn create_exclusive_temp(dir: &Path) -> Result<(std::path::PathBuf, std::fs::File)> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);

    let mut last: Option<std::io::Error> = None;
    for _ in 0..64 {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!("{STORE_FILE}.{}.{seq}.tmp", std::process::id()));
        match std::fs::File::create_new(&path) {
            Ok(file) => return Ok((path, file)),
            // Someone else holds this name: take the next one rather than fail.
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => last = Some(e),
            Err(e) => return Err(e.into()),
        }
    }
    Err(last
        .unwrap_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "no free temp name for the store",
            )
        })
        .into())
}

impl<P: for<'de> Deserialize<'de>> FlatIndex<P> {
    /// Load the store from `dir/store.bin`. Errors if the file is missing or
    /// corrupt; the caller decides whether to fall back to `new`. The caller
    /// should also compare [`version`](Self::version) to the configured model
    /// and rebuild on mismatch.
    pub fn open(dir: &Path) -> Result<Self> {
        let bytes = std::fs::read(dir.join(STORE_FILE))?;
        let p: PersistedOwned<P> =
            bincode::deserialize(&bytes).map_err(|e| Error::Decode(e.to_string()))?;
        // A store whose vectors don't all match `dim` — corruption, or an older
        // buggy writer — must not load: `search` would zip the query against a
        // wrong-length vector and return a bogus score. Fail so the caller (told
        // to fall back to `new` only on error) rebuilds instead.
        if let Some(bad) = p.records.iter().find(|r| r.qvec.len() != p.dim) {
            return Err(Error::Decode(format!(
                "record {:?} has {} dims, expected {}",
                bad.id,
                bad.qvec.len(),
                p.dim
            )));
        }
        let mut index = FlatIndex {
            dim: p.dim,
            version: p.version,
            records: p.records,
            by_id: HashMap::new(),
        };
        index.rebuild_index();
        Ok(index)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn norm(mut v: Vec<f32>) -> Vec<f32> {
        let n: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        for x in &mut v {
            *x /= n;
        }
        v
    }

    fn h(s: &str) -> [u8; 32] {
        content_hash(s.as_bytes())
    }

    #[test]
    fn dense_snapshot_stops_before_scanning_the_remaining_records() {
        let mut index = FlatIndex::new(2, "test");
        for id in 0..100 {
            index
                .upsert(id.to_string(), &[1.0, 0.0], [0; 32], id)
                .unwrap();
        }
        let visited = std::cell::Cell::new(0);
        let result = index.query_snapshot_cancelled(
            &[1.0, 0.0],
            |_| {
                visited.set(visited.get() + 1);
                true
            },
            &|| visited.get() >= 3,
        );
        assert!(matches!(result, Err(Error::Cancelled)));
        assert_eq!(visited.get(), 3);
    }
    #[test]
    fn digest_cancellation_preserves_the_normal_digest_contract() {
        let bytes = vec![7; 32768];
        assert_eq!(
            content_hash_cancelled(&bytes, &|| false).unwrap(),
            content_hash(&bytes)
        );
        let calls = std::cell::Cell::new(0);
        assert!(matches!(
            content_hash_cancelled(&bytes, &|| {
                calls.set(calls.get() + 1);
                calls.get() > 2
            }),
            Err(Error::Cancelled)
        ));
        assert_eq!(calls.get(), 3);
    }
    #[test]
    fn content_hash_is_deterministic_and_distinguishing() {
        assert_eq!(content_hash(b"fn a() {}"), content_hash(b"fn a() {}"));
        assert_ne!(content_hash(b"fn a() {}"), content_hash(b"fn a() {} "));
    }

    #[test]
    fn search_ranks_by_cosine() {
        let mut ix = FlatIndex::<String>::new(4, "test");
        for (id, v) in [
            ("near", vec![0.9, 0.1, 0.0, 0.0]),
            ("mid", vec![0.5, 0.5, 0.0, 0.0]),
            ("far", vec![0.0, 1.0, 0.0, 0.0]),
        ] {
            ix.upsert(id.into(), &norm(v), h(id), id.into()).unwrap();
        }

        let q = norm(vec![1.0, 0.0, 0.0, 0.0]);
        let hits = ix.search(&q, 3).unwrap();
        assert_eq!(
            hits.iter().map(|(_, p)| p.as_str()).collect::<Vec<_>>(),
            ["near", "mid", "far"],
            "closest cosine first"
        );
        assert!(
            hits[0].0 > hits[1].0 && hits[1].0 > hits[2].0,
            "scores descend"
        );
        assert_eq!(ix.search(&q, 1).unwrap().len(), 1, "top-1 only");
    }

    #[test]
    fn upsert_replaces_by_id() {
        let mut ix = FlatIndex::<String>::new(2, "test");
        ix.upsert("x".into(), &norm(vec![1.0, 0.0]), h("v1"), "v1".into())
            .unwrap();
        ix.upsert("x".into(), &norm(vec![0.0, 1.0]), h("v2"), "v2".into())
            .unwrap();
        assert_eq!(ix.len(), 1, "same id replaces, not appends");
        let hit = ix.search(&norm(vec![0.0, 1.0]), 1).unwrap();
        assert_eq!(hit[0].1, "v2", "latest payload wins");
    }

    #[test]
    fn is_fresh_tracks_content_hash() {
        let mut ix = FlatIndex::<String>::new(2, "test");
        ix.upsert("x".into(), &norm(vec![1.0, 0.0]), h("code"), "p".into())
            .unwrap();
        assert!(ix.is_fresh("x", &h("code")));
        assert!(!ix.is_fresh("x", &h("edited")), "changed content is stale");
        assert!(
            !ix.is_fresh("missing", &h("code")),
            "absent id is not fresh"
        );
    }

    #[test]
    fn delete_removes_and_reindexes() {
        let mut ix = FlatIndex::<String>::new(2, "test");
        ix.upsert("a".into(), &norm(vec![1.0, 0.0]), h("a"), "a".into())
            .unwrap();
        ix.upsert("b".into(), &norm(vec![0.0, 1.0]), h("b"), "b".into())
            .unwrap();
        ix.delete(&["a".into()]);
        assert_eq!(ix.len(), 1);
        assert!(!ix.is_fresh("a", &h("a")));
        // b is still findable and its index map is intact for a later upsert.
        assert!(ix.is_fresh("b", &h("b")));
        ix.upsert("b".into(), &norm(vec![0.0, 1.0]), h("b2"), "b2".into())
            .unwrap();
        assert_eq!(ix.len(), 1);
        assert_eq!(ix.search(&norm(vec![0.0, 1.0]), 1).unwrap()[0].1, "b2");
    }

    #[test]
    fn wrong_dim_is_a_real_error() {
        // The dim check must survive release builds (not a debug_assert): a
        // mismatched vector is a real error, never silently stored or compared
        // on a truncated prefix.
        let mut ix = FlatIndex::<String>::new(4, "test");
        assert!(matches!(
            ix.upsert("x".into(), &[1.0, 0.0], h("x"), "x".into()),
            Err(Error::Dim {
                expected: 4,
                got: 2
            })
        ));
        assert_eq!(ix.len(), 0, "the bad vector was not stored");
        assert!(matches!(
            ix.search(&[1.0, 0.0], 1),
            Err(Error::Dim {
                expected: 4,
                got: 2
            })
        ));
    }

    #[test]
    fn save_open_round_trip_preserves_version() {
        let dir = tempfile::tempdir().unwrap();
        let mut ix = FlatIndex::<String>::new(4, "arctic-embed-xs:384");
        for (id, v) in [
            ("near", vec![0.9, 0.1, 0.0, 0.0]),
            ("far", vec![0.0, 1.0, 0.0, 0.0]),
        ] {
            ix.upsert(id.into(), &norm(v), h(id), id.into()).unwrap();
        }
        ix.save(dir.path()).unwrap();

        let loaded = FlatIndex::<String>::open(dir.path()).unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded.dim(), 4);
        assert_eq!(
            loaded.version(),
            "arctic-embed-xs:384",
            "the model identity persists, so a caller can detect a model swap"
        );
        assert!(loaded.is_fresh("near", &h("near")));
        let q = norm(vec![1.0, 0.0, 0.0, 0.0]);
        assert_eq!(
            loaded.search(&q, 1).unwrap()[0].1,
            "near",
            "ranking survives persistence"
        );
    }

    #[test]
    fn save_overwrites_an_existing_store() {
        // The second save must replace store.bin, not error — on every platform
        // scout ships, Windows included (fs::rename replace-if-exists).
        let dir = tempfile::tempdir().unwrap();
        let mut ix = FlatIndex::<String>::new(2, "test");
        ix.upsert("a".into(), &norm(vec![1.0, 0.0]), h("a"), "a".into())
            .unwrap();
        ix.save(dir.path()).unwrap();
        ix.upsert("b".into(), &norm(vec![0.0, 1.0]), h("b"), "b".into())
            .unwrap();
        ix.save(dir.path())
            .expect("second save overwrites the existing store");

        let loaded = FlatIndex::<String>::open(dir.path()).unwrap();
        assert_eq!(loaded.len(), 2, "the overwrite persisted both records");
    }

    #[test]
    fn a_saves_temp_file_is_private_to_this_process_and_left_behind_by_nobody() {
        // The destination is a shared path, so two scout processes can be writing
        // it at once. A fixed temp name would let their bytes interleave in one
        // file and produce a store that fails to open — after which the whole
        // repository is re-embedded. The temp name must therefore be per-process,
        // and a completed save must leave no residue at all.
        let dir = tempfile::tempdir().unwrap();
        let mut ix = FlatIndex::<String>::new(2, "test");
        ix.upsert("a".into(), &norm(vec![1.0, 0.0]), h("a"), "a".into())
            .unwrap();

        // A foreign process' temp file is present and must be irrelevant to us.
        let foreign = dir.path().join(format!("{STORE_FILE}.999999.tmp"));
        std::fs::write(&foreign, b"not our bytes").unwrap();

        ix.save(dir.path()).unwrap();

        let leftovers: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert_eq!(
            leftovers,
            vec![format!("{STORE_FILE}.999999.tmp")],
            "our own temp is consumed by the rename; the foreign one is untouched"
        );
        assert!(
            !leftovers.iter().any(|n| n == &format!("{STORE_FILE}.tmp")),
            "no process-shared temp name may be used"
        );
        assert_eq!(
            FlatIndex::<String>::open(dir.path()).unwrap().len(),
            1,
            "the store opens cleanly despite a foreign temp file beside it"
        );
    }

    #[test]
    fn open_missing_store_errors() {
        let dir = tempfile::tempdir().unwrap();
        assert!(FlatIndex::<String>::open(dir.path()).is_err());
    }

    #[test]
    fn open_rejects_a_length_mismatched_store() {
        // Hand-write a store whose record vector doesn't match `dim` (corruption
        // or an older buggy writer). open() must reject it so search never
        // compares a truncated prefix — the caller rebuilds on the error.
        let dir = tempfile::tempdir().unwrap();
        let bad = vec![Record {
            id: "x".into(),
            hash: [0u8; 32],
            qvec: vec![1i8, 2, 3], // 3 dims in a dim-4 store
            payload: "p".to_string(),
        }];
        let view = PersistedRef {
            dim: 4,
            version: "test",
            records: &bad,
        };
        std::fs::write(
            dir.path().join(STORE_FILE),
            bincode::serialize(&view).unwrap(),
        )
        .unwrap();
        assert!(matches!(
            FlatIndex::<String>::open(dir.path()),
            Err(Error::Decode(_))
        ));
    }

    #[test]
    fn entries_exposes_every_record_for_rebuild() {
        // The rebuild-on-open path (scout-semantic) reconstructs its per-file
        // map from this: every id, its content hash, and its payload.
        let mut ix = FlatIndex::<String>::new(2, "test");
        ix.upsert("a".into(), &norm(vec![1.0, 0.0]), h("ca"), "pa".into())
            .unwrap();
        ix.upsert("b".into(), &norm(vec![0.0, 1.0]), h("cb"), "pb".into())
            .unwrap();
        let by_id: std::collections::HashMap<&str, (&[u8; 32], &String)> =
            ix.entries().map(|(id, hash, p)| (id, (hash, p))).collect();
        assert_eq!(by_id.len(), 2);
        assert_eq!(by_id["a"], (&h("ca"), &"pa".to_string()));
        assert_eq!(by_id["b"], (&h("cb"), &"pb".to_string()));
    }

    #[test]
    fn int8_ranking_matches_f32_reference() {
        // Well-separated vectors: the int8 quantization must not reorder them
        // vs an exact f32 cosine.
        let vecs: Vec<Vec<f32>> = (0..12)
            .map(|i| {
                let mut v = vec![0.0f32; 12];
                v[i] = 1.0;
                v[(i + 1) % 12] = 0.3;
                v[(i + 2) % 12] = 0.1;
                norm(v)
            })
            .collect();
        let mut ix = FlatIndex::<usize>::new(12, "test");
        for (i, v) in vecs.iter().enumerate() {
            ix.upsert(i.to_string(), v, h(&i.to_string()), i).unwrap();
        }
        let q = &vecs[5];
        let int8_order: Vec<usize> = ix
            .search(q, 5)
            .unwrap()
            .into_iter()
            .map(|(_, &p)| p)
            .collect();
        let mut f32_order: Vec<usize> = (0..vecs.len()).collect();
        f32_order.sort_by(|&a, &b| {
            let ca: f32 = q.iter().zip(&vecs[a]).map(|(x, y)| x * y).sum();
            let cb: f32 = q.iter().zip(&vecs[b]).map(|(x, y)| x * y).sum();
            cb.total_cmp(&ca)
        });
        assert_eq!(int8_order, f32_order[..5], "int8 preserves f32 ranking");
    }
}
