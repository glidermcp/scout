//! An Okapi BM25 index over the same chunks [`crate::FlatIndex`] holds vectors
//! for — the lexical half of hybrid retrieval.
//!
//! **Why the spine has one at all.** The semantic tier was dense-only, and a
//! near-verbatim quotation of a sentence ranked 33rd while a literal search
//! found it at once. Scout had no relevance-ranked lexical retrieval to fuse
//! with: fff is subsequence matching, and the strict tier is exhaustive grep
//! with no ranking. Measured across three corpora, fusing this leg with the
//! dense one beats dense alone on every corpus, and on four probes of five —
//! see `semantic-performance.md`.
//!
//! Generic over the payload `P` and keyed by the same caller-supplied id, so a
//! fusion is a join on that id rather than a reconciliation of two different
//! notions of a result. It carries the same content hash, so the freshness gate
//! that decides what to re-embed decides what to re-index.
//!
//! It persists **beside** the vector store rather than inside it, and that is
//! load-bearing: the vectors stay valid when this index is absent or its
//! tokenizer changes, so adding or rebuilding the lexical leg never costs a
//! user a re-embed.
//!
//! **It costs more disk than the vectors do.** Measured over a real repository
//! — 926 files, 10,302 chunks — `sparse.bin` is 16.4 MB against `store.bin`'s
//! 9.7 MB, a ratio of 1.7. Int8 vectors are a fixed 384 bytes per chunk, while
//! this stores every distinct term as its own string in every record holding
//! it, so the ratio rises on short chunks (2.5 over a docs-only corpus). The
//! obvious fix is a term dictionary, storing ids rather than repeated strings;
//! it is not done here because nothing has reported the size as a problem, and
//! an unmeasured optimization is how this tier has been wrong before.

use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::Path;

/// The on-disk file inside the store directory, beside `store.bin`.
const STORE_FILE: &str = "sparse.bin";

/// Okapi's conventional parameters. Untuned on purpose: a tuned constant is one
/// more thing a measurement cannot separate from the change it is testing.
const K1: f32 = 1.2;
const B: f32 = 0.75;

/// How many distinct terms of a query reach the postings.
///
/// The dense leg truncates its input at the model's 512 positions, so an
/// enormous query costs it a bounded forward pass. This leg had no such bound:
/// `find` accepts a query of any length, and a pasted document would walk one
/// posting list per occurrence with no deadline. The two legs now stop at the
/// same order of magnitude. A real question is far under it.
const MAX_QUERY_TERMS: usize = 512;

/// Split text into index terms, for code and prose together.
///
/// Lowercased and split on anything not alphanumeric, so `handle_request`
/// becomes "handle" and "request" — and a query naming the identifier splits
/// the same way, so the two meet on the parts without needing a joined form.
///
/// `camelCase` is different and does need one, because nothing splits
/// `HttpRequest` for the query: the parts **and** the whole are emitted
/// ("http", "request", "httprequest"). An acronym running into a word splits
/// too — `HTTPRequest` is "http" and "request", not one opaque token — while an
/// acronym standing alone (`HTTP`) stays whole. A token that is not compound is emitted
/// once, or its term frequency would double and BM25 would rank ordinary prose
/// above identifiers.
///
/// No stemming. It is a separate lever, and folding it in here would leave any
/// measurement unable to say which change did the work.
pub fn tokenize(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw in text.split(|c: char| !c.is_alphanumeric()) {
        if raw.is_empty() {
            continue;
        }
        let chars: Vec<char> = raw.chars().collect();
        let mut parts: Vec<String> = Vec::new();
        let mut current = String::new();
        for (i, &ch) in chars.iter().enumerate() {
            let prev_lower = i > 0 && (chars[i - 1].is_lowercase() || chars[i - 1].is_numeric());
            // Two boundaries, not one. `lowerUpper` splits `handleRequest`; the
            // second splits an acronym from the word it runs into, so
            // `HTTPRequest` is http + request rather than one opaque token. An
            // upper-to-upper run with no following lowercase is an acronym in
            // its own right (`HTTP`) and must not be cut.
            let acronym_end = ch.is_uppercase()
                && i > 0
                && chars[i - 1].is_uppercase()
                && chars.get(i + 1).is_some_and(|n| n.is_lowercase());
            if ch.is_uppercase() && (prev_lower || acronym_end) && !current.is_empty() {
                parts.push(std::mem::take(&mut current));
            }
            // Unicode, not ASCII: the whole token is lowercased with
            // `to_lowercase`, so an ASCII-only fold here would emit `Äpfel` as a
            // part while the query `Äpfel Baum` tokenizes to `äpfel`, and the
            // two would never meet.
            current.extend(ch.to_lowercase());
        }
        if !current.is_empty() {
            parts.push(current);
        }
        if parts.len() > 1 {
            out.extend(parts);
        }
        out.push(raw.to_lowercase());
    }
    out
}

#[derive(Serialize, Deserialize)]
struct Record<P> {
    id: String,
    hash: [u8; 32],
    /// Term frequencies. The chunk's text is **not** kept — BM25 needs only
    /// these counts, and storing the text would duplicate the working tree.
    terms: Vec<(String, u32)>,
    /// Token count, for BM25's length normalization.
    len: u32,
    payload: P,
}

/// Filtered corpus facts and query postings for joint BM25 ranking.
#[derive(Clone, Debug, Default)]
pub struct SparseQueryStats {
    pub documents: usize,
    pub total_len: u64,
    pub document_frequencies: std::collections::BTreeMap<String, usize>,
}
impl SparseQueryStats {
    pub fn extend(&mut self, other: &Self) {
        self.documents += other.documents;
        self.total_len += other.total_len;
        for (term, count) in &other.document_frequencies {
            *self.document_frequencies.entry(term.clone()).or_default() += count;
        }
    }
}
#[derive(Clone, Debug)]
pub struct SparseQueryRecord<P> {
    pub id: String,
    pub len: u32,
    pub terms: Vec<(String, u32)>,
    pub payload: P,
}
impl<P> SparseQueryRecord<P> {
    pub fn score(&self, stats: &SparseQueryStats) -> f32 {
        let n = stats.documents as f32;
        if n == 0.0 {
            return 0.0;
        }
        let avg = (stats.total_len as f32 / n).max(1.0);
        let norm = 1.0 - B + B * self.len as f32 / avg;
        self.terms
            .iter()
            .map(|(term, tf)| {
                let df = *stats.document_frequencies.get(term).unwrap_or(&0) as f32;
                let idf = ((n - df + 0.5) / (df + 0.5) + 1.0).ln();
                let tf = *tf as f32;
                idf * (tf * (K1 + 1.0)) / (tf + K1 * norm)
            })
            .sum()
    }
}

pub struct SparseIndex<P> {
    version: String,
    records: Vec<Record<P>>,
    by_id: HashMap<String, usize>,
    /// term → (record index, term frequency). Derived from `records`, never
    /// persisted: rebuilding it on open costs one pass and keeps the on-disk
    /// format free of an index into itself.
    postings: HashMap<String, Vec<(usize, u32)>>,
    total_len: u64,
}

impl<P> SparseIndex<P> {
    /// `version` identifies the chunker scheme and tokenizer this index was
    /// built for. It is **its own** version, deliberately not the vector
    /// store's: a tokenizer change must rebuild this index without touching a
    /// single embedding.
    pub fn new(version: impl Into<String>) -> Self {
        SparseIndex {
            version: version.into(),
            records: Vec::new(),
            by_id: HashMap::new(),
            postings: HashMap::new(),
            total_len: 0,
        }
    }

    pub fn version(&self) -> &str {
        &self.version
    }

    pub fn len(&self) -> usize {
        self.records.len()
    }

    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    /// Whether `id` is present with exactly `hash` — the skip-if-unchanged gate,
    /// the same one the vector index uses.
    pub fn is_fresh(&self, id: &str, hash: &[u8; 32]) -> bool {
        self.by_id
            .get(id)
            .is_some_and(|&i| &self.records[i].hash == hash)
    }

    /// Index `text` under `id`, replacing any previous entry for it.
    pub fn upsert(&mut self, id: String, text: &str, hash: [u8; 32], payload: P) {
        let terms = tokenize(text);
        let len = terms.len() as u32;
        let mut counts: HashMap<String, u32> = HashMap::new();
        for t in terms {
            *counts.entry(t).or_insert(0) += 1;
        }
        let terms: Vec<(String, u32)> = counts.into_iter().collect();
        let record = Record {
            id: id.clone(),
            hash,
            terms,
            len,
            payload,
        };

        match self.by_id.get(&id).copied() {
            // Replacing in place keeps every posting index valid, so only this
            // record's own postings need touching — the reason `delete` is the
            // only operation that rebuilds them.
            Some(i) => {
                self.retract(i);
                self.total_len -= self.records[i].len as u64;
                self.records[i] = record;
                self.post(i);
                self.total_len += len as u64;
            }
            None => {
                let i = self.records.len();
                self.by_id.insert(id, i);
                self.records.push(record);
                self.post(i);
                self.total_len += len as u64;
            }
        }
    }

    /// Remove the records for these ids (absent ids are ignored).
    pub fn delete(&mut self, ids: &[String]) {
        if ids.is_empty() {
            return;
        }
        let drop: std::collections::HashSet<&String> = ids.iter().collect();
        let before = self.records.len();
        self.records.retain(|r| !drop.contains(&r.id));
        if self.records.len() != before {
            // `retain` shifts every index after the first removal, so both maps
            // are derived again. Deletion follows a file leaving the workspace,
            // which is rare beside the upsert path a cold build runs thousands
            // of times — so this is the operation that pays.
            self.rebuild();
        }
    }

    // Both of these move the record's terms out and put them back, rather than
    // cloning them. A cold build calls `post` once per chunk and `retract` once
    // per replaced chunk, so cloning a term vector here would allocate every
    // term string again on each call — thousands of times over a repository.
    fn post(&mut self, i: usize) {
        let terms = std::mem::take(&mut self.records[i].terms);
        for (term, tf) in &terms {
            // The key must be owned, so this clone is the allocation that
            // becomes the map entry rather than a wasted copy.
            self.postings
                .entry(term.clone())
                .or_default()
                .push((i, *tf));
        }
        self.records[i].terms = terms;
    }

    fn retract(&mut self, i: usize) {
        let terms = std::mem::take(&mut self.records[i].terms);
        for (term, _) in &terms {
            if let Some(p) = self.postings.get_mut(term) {
                p.retain(|(doc, _)| *doc != i);
                if p.is_empty() {
                    self.postings.remove(term);
                }
            }
        }
        self.records[i].terms = terms;
    }

    fn rebuild(&mut self) {
        self.by_id = self
            .records
            .iter()
            .enumerate()
            .map(|(i, r)| (r.id.clone(), i))
            .collect();
        self.postings.clear();
        self.total_len = 0;
        for i in 0..self.records.len() {
            self.total_len += self.records[i].len as u64;
            self.post(i);
        }
    }

    /// Capture scope-filtered statistics before any result or candidate cap.
    pub fn query_snapshot(
        &self,
        query: &str,
        keeps: impl Fn(&P) -> bool,
    ) -> (SparseQueryStats, Vec<SparseQueryRecord<P>>)
    where
        P: Clone,
    {
        self.query_snapshot_cancelled(query, keeps, &|| false)
            .expect("an uncancelled snapshot succeeds")
    }

    pub fn query_snapshot_cancelled(
        &self,
        query: &str,
        keeps: impl Fn(&P) -> bool,
        cancel: &dyn Fn() -> bool,
    ) -> crate::Result<(SparseQueryStats, Vec<SparseQueryRecord<P>>)>
    where
        P: Clone,
    {
        crate::check_cancelled(cancel)?;
        let mut terms = std::collections::BTreeSet::new();
        for term in tokenize(query) {
            crate::check_cancelled(cancel)?;
            if terms.len() >= MAX_QUERY_TERMS {
                break;
            }
            terms.insert(term);
        }
        let mut stats = SparseQueryStats::default();
        let mut records = Vec::new();
        for record in &self.records {
            crate::check_cancelled(cancel)?;
            if !keeps(&record.payload) {
                continue;
            }
            stats.documents += 1;
            stats.total_len += record.len as u64;
            let mut matching = Vec::new();
            for term in &terms {
                for (name, tf) in &record.terms {
                    crate::check_cancelled(cancel)?;
                    if name == term {
                        matching.push((term.clone(), *tf));
                        break;
                    }
                }
            }
            for (term, _) in &matching {
                *stats.document_frequencies.entry(term.clone()).or_default() += 1;
            }
            if !matching.is_empty() {
                records.push(SparseQueryRecord {
                    id: record.id.clone(),
                    len: record.len,
                    terms: matching,
                    payload: record.payload.clone(),
                });
            }
        }
        crate::check_cancelled(cancel)?;
        Ok((stats, records))
    }

    /// Top-`k` records by BM25, highest first. A document sharing no term with
    /// the query scores zero and is not returned at all — which is what lets a
    /// fusion leave such documents to the dense leg rather than ranking them
    /// arbitrarily.
    pub fn search(&self, query: &str, k: usize) -> Vec<(f32, &P)> {
        if k == 0 || self.records.is_empty() {
            return Vec::new();
        }
        let n = self.records.len() as f32;
        let avg = (self.total_len as f32 / n).max(1.0);
        let mut scores: HashMap<usize, f32> = HashMap::new();
        // **Each distinct term once.** Okapi weights a term by how often it
        // occurs in the *document*, not in the query, so scanning a repeated
        // query term again both re-walks its whole posting list and adds its
        // contribution a second time — a query saying "error" twice would rank
        // by "error" twice as hard as one saying it once, which is not a
        // difference in what was asked. Deduplicating fixes the ranking and
        // removes the cost at the same time.
        let mut seen: HashSet<String> = HashSet::new();
        for term in tokenize(query) {
            if seen.len() >= MAX_QUERY_TERMS {
                break;
            }
            if !seen.insert(term.clone()) {
                continue;
            }
            let Some(posting) = self.postings.get(&term) else {
                continue;
            };
            let df = posting.len() as f32;
            let idf = ((n - df + 0.5) / (df + 0.5) + 1.0).ln();
            for &(doc, tf) in posting {
                let tf = tf as f32;
                let norm = 1.0 - B + B * self.records[doc].len as f32 / avg;
                *scores.entry(doc).or_insert(0.0) += idf * (tf * (K1 + 1.0)) / (tf + K1 * norm);
            }
        }
        let mut ranked: Vec<(f32, usize)> = scores.into_iter().map(|(i, s)| (s, i)).collect();
        // By score, then by id, so two runs over one index rank identically.
        ranked.sort_by(|a, b| {
            b.0.total_cmp(&a.0)
                .then_with(|| self.records[a.1].id.cmp(&self.records[b.1].id))
        });
        ranked.truncate(k);
        ranked
            .into_iter()
            .map(|(s, i)| (s, &self.records[i].payload))
            .collect()
    }
}

#[derive(Serialize)]
struct PersistedRef<'a, P> {
    version: &'a str,
    records: &'a [Record<P>],
}

#[derive(Deserialize)]
struct PersistedOwned<P> {
    version: String,
    records: Vec<Record<P>>,
}

impl<P: Serialize> SparseIndex<P> {
    /// Write the index to `dir/sparse.bin`, beside the vector store.
    ///
    /// Only the records are persisted; `postings` is derived on open. The
    /// write goes to an exclusively-created temp file and is renamed onto the
    /// destination, for the same reason the vector store does it — two scout
    /// processes may share one workspace, and interleaved writes would produce
    /// a file that fails to load.
    pub fn save(&self, dir: &Path) -> Result<()> {
        std::fs::create_dir_all(dir)?;
        let view = PersistedRef {
            version: &self.version,
            records: &self.records,
        };
        let bytes = bincode::serialize(&view).map_err(|e| Error::Decode(e.to_string()))?;
        let (tmp, mut file) = crate::index::create_exclusive_temp(dir)?;
        let write_then_rename = || -> Result<()> {
            file.write_all(&bytes)?;
            file.sync_all()?;
            drop(file);
            std::fs::rename(&tmp, dir.join(STORE_FILE))?;
            Ok(())
        };
        let result = write_then_rename();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result
    }
}

impl<P: for<'de> Deserialize<'de>> SparseIndex<P> {
    /// Load from `dir/sparse.bin`. Errors when the file is missing or corrupt;
    /// the caller falls back to `new` and rebuilds, which costs chunking but
    /// **never** re-embedding.
    pub fn open(dir: &Path) -> Result<Self> {
        let bytes = std::fs::read(dir.join(STORE_FILE))?;
        let p: PersistedOwned<P> =
            bincode::deserialize(&bytes).map_err(|e| Error::Decode(e.to_string()))?;
        let mut index = SparseIndex {
            version: p.version,
            records: p.records,
            by_id: HashMap::new(),
            postings: HashMap::new(),
            total_len: 0,
        };
        index.rebuild();
        Ok(index)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(s: &str) -> [u8; 32] {
        crate::content_hash(s.as_bytes())
    }

    fn index_of(docs: &[(&str, &str)]) -> SparseIndex<String> {
        let mut ix = SparseIndex::new("test");
        for (id, text) in docs {
            ix.upsert(id.to_string(), text, h(text), id.to_string());
        }
        ix
    }

    #[test]
    fn sparse_snapshot_stops_inside_a_large_record() {
        let text = (0..2000)
            .map(|number| format!("term{number}"))
            .collect::<Vec<_>>()
            .join(" ");
        let index = index_of(&[("one", &text)]);
        let calls = std::cell::Cell::new(0);
        let result = index.query_snapshot_cancelled("absent", |_| true, &|| {
            calls.set(calls.get() + 1);
            calls.get() > 20
        });
        assert!(matches!(result, Err(Error::Cancelled)));
        assert_eq!(calls.get(), 21);
    }
    #[test]
    fn filtered_root_statistics_equal_one_union_index() {
        let left = index_of(&[
            ("a:one", "needle needle short"),
            ("a:excluded", "needle noise noise noise"),
        ]);
        let right = index_of(&[
            ("b:one", "needle other words words words"),
            ("b:two", "unrelated text"),
        ]);
        let union = index_of(&[
            ("a:one", "needle needle short"),
            ("b:one", "needle other words words words"),
            ("b:two", "unrelated text"),
        ]);
        let (mut stats, mut records) =
            left.query_snapshot("needle words", |id| !id.ends_with("excluded"));
        let (other, extra) = right.query_snapshot("needle words", |_| true);
        stats.extend(&other);
        records.extend(extra);
        assert_eq!(stats.documents, 3);
        assert_eq!(stats.document_frequencies["needle"], 2);
        let expected = union.search("needle words", usize::MAX);
        for record in records {
            let score = expected
                .iter()
                .find(|(_, id)| **id == record.payload)
                .unwrap()
                .0;
            assert!((score - record.score(&stats)).abs() < 0.00001);
        }
    }

    #[test]
    fn a_compound_identifier_is_reachable_by_its_parts_and_whole() {
        let t = tokenize("fn handle_request(req: HttpRequest)");
        for want in ["handle", "request", "http", "httprequest"] {
            assert!(t.contains(&want.to_string()), "{want:?} missing from {t:?}");
        }
        // An acronym running into a word, which a lower-to-upper rule alone
        // never separates: "HTTP request" as a query must reach `HTTPRequest`.
        let acronym = tokenize("HTTPRequest");
        for want in ["http", "request", "httprequest"] {
            assert!(
                acronym.contains(&want.to_string()),
                "{want:?} missing from {acronym:?}"
            );
        }
        // An acronym on its own is a word, not something to cut up.
        assert_eq!(tokenize("HTTP"), vec!["http".to_string()]);
        // Non-ASCII folds too, or a part would stay uppercase while the same
        // word written separately in a query folds and the two never meet.
        let unicode = tokenize("ÄpfelBaum");
        for want in ["äpfel", "baum", "äpfelbaum"] {
            assert!(
                unicode.contains(&want.to_string()),
                "{want:?} missing from {unicode:?}"
            );
        }
        assert_eq!(tokenize("IOError"), vec!["io", "error", "ioerror"]);
        // Emitted once, or an ordinary word would outweigh an identifier.
        let plain = tokenize("the watcher drops the event");
        assert_eq!(plain.iter().filter(|w| *w == "watcher").count(), 1);
    }

    #[test]
    fn the_chunk_holding_the_phrase_wins() {
        let ix = index_of(&[
            (
                "a",
                "the persisted store version pins the chunker scheme so upgrading re-embeds each provisioned repo once",
            ),
            (
                "b",
                "the watcher debounces file change events and drains them in batches",
            ),
            (
                "c",
                "a lease never blocks and never grants zero workers to a query",
            ),
        ]);
        let hits = ix.search("re-embeds each provisioned repo", 3);
        assert_eq!(hits[0].1, "a", "the quoted chunk ranks first: {hits:?}");
    }

    #[test]
    fn repeating_a_query_term_changes_neither_the_ranking_nor_the_work() {
        // Okapi weights a term by its frequency in the *document*. Scanning a
        // repeated query term again added its contribution a second time, so a
        // query saying one word twice ranked by that word twice as hard — and
        // walked its whole posting list twice to do it. `find` accepts a query
        // of any length, so a pasted document was both mis-scored and unbounded.
        let ix = index_of(&[
            ("a", "the watcher debounces file change events"),
            ("b", "a lease never blocks and never grants zero workers"),
        ]);
        let plain: Vec<_> = ix.search("watcher lease", 2);
        let repeated: Vec<_> = ix.search("watcher watcher watcher watcher lease", 2);
        assert_eq!(
            plain.iter().map(|h| h.1).collect::<Vec<_>>(),
            repeated.iter().map(|h| h.1).collect::<Vec<_>>(),
            "repetition is not a stronger question: {plain:?} vs {repeated:?}"
        );
        for (p, r) in plain.iter().zip(repeated.iter()) {
            assert_eq!(p.0, r.0, "and it does not change the scores either");
        }
    }

    #[test]
    fn a_very_long_query_stops_at_the_term_cap() {
        // The dense leg truncates at the model's 512 positions; this one had no
        // bound at all. Distinct terms, so deduplication cannot be what stops it.
        let ix = index_of(&[("a", "the watcher debounces file change events")]);
        let flood: String = (0..MAX_QUERY_TERMS + 50)
            .map(|i| format!("t{i} "))
            .collect();
        assert!(
            ix.search(&format!("{flood} watcher"), 2).is_empty(),
            "the real term sat past the cap and was never reached"
        );
        assert_eq!(
            ix.search(&format!("watcher {flood}"), 2).len(),
            1,
            "while a query whose terms fit still answers"
        );
    }

    #[test]
    fn a_query_sharing_no_term_returns_nothing() {
        // What lets a fusion leave these documents to the dense leg instead of
        // ranking them arbitrarily.
        let ix = index_of(&[("a", "the watcher drains a batch")]);
        assert!(ix.search("zzzznotaterm", 5).is_empty());
    }

    #[test]
    fn upsert_replaces_and_the_old_text_stops_matching() {
        let mut ix = index_of(&[("a", "the watcher debounces events")]);
        ix.upsert("a".into(), "a lease never blocks", h("v2"), "a".into());
        assert_eq!(ix.len(), 1, "same id replaces, not appends");
        assert!(
            ix.search("debounces", 5).is_empty(),
            "the replaced text no longer matches"
        );
        assert_eq!(ix.search("lease", 5)[0].1, "a");
    }

    #[test]
    fn delete_removes_the_record_and_its_postings() {
        let mut ix = index_of(&[
            ("a", "the watcher debounces"),
            ("b", "a lease never blocks"),
        ]);
        ix.delete(&["a".into()]);
        assert_eq!(ix.len(), 1);
        assert!(ix.search("debounces", 5).is_empty());
        // The survivor is still findable, and its postings still point at it —
        // `retain` shifted its index, so this is the rebuild being exercised.
        assert_eq!(ix.search("lease", 5)[0].1, "b");
    }

    #[test]
    fn freshness_tracks_the_content_hash() {
        let ix = index_of(&[("a", "the watcher debounces")]);
        assert!(ix.is_fresh("a", &h("the watcher debounces")));
        assert!(!ix.is_fresh("a", &h("edited")));
        assert!(!ix.is_fresh("missing", &h("the watcher debounces")));
    }

    #[test]
    fn save_open_round_trip_preserves_ranking_and_version() {
        let dir = tempfile::tempdir().unwrap();
        let ix = index_of(&[
            ("a", "the persisted store pins the chunker scheme"),
            ("b", "a lease never blocks and never grants zero"),
        ]);
        ix.save(dir.path()).unwrap();

        let loaded = SparseIndex::<String>::open(dir.path()).unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded.version(), "test");
        assert!(loaded.is_fresh("a", &h("the persisted store pins the chunker scheme")));
        // Postings are rebuilt on open, so search works without a save of them.
        assert_eq!(loaded.search("chunker scheme", 2)[0].1, "a");
    }

    #[test]
    fn open_missing_index_errors_so_the_caller_rebuilds() {
        let dir = tempfile::tempdir().unwrap();
        assert!(SparseIndex::<String>::open(dir.path()).is_err());
    }

    #[test]
    fn ranking_is_stable_across_two_identical_indexes() {
        // Two runs over one corpus must agree, or paging would reorder beneath
        // a caller. Ties break on id, which insertion order must not disturb.
        let forward = index_of(&[
            ("a", "watcher batch"),
            ("b", "watcher batch"),
            ("c", "watcher"),
        ]);
        let backward = index_of(&[
            ("c", "watcher"),
            ("b", "watcher batch"),
            ("a", "watcher batch"),
        ]);
        let ids = |ix: &SparseIndex<String>| -> Vec<String> {
            ix.search("watcher batch", 3)
                .into_iter()
                .map(|(_, p)| p.clone())
                .collect()
        };
        assert_eq!(ids(&forward), ids(&backward));
    }
}
