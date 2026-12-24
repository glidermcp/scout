//! Bounded, immutable result sets for fuzzy continuation.
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    sync::Mutex,
    time::{Duration, Instant},
};

const TTL: Duration = Duration::from_secs(120);
const MAX_BYTES: usize = 32 * 1024 * 1024;
const MAX_ENTRIES: usize = 32;
const ZERO_PAGE: &str = "The page size is zero. Set limits.take-max to a positive value.";
const RESTART: &str =
    "The fuzzy snapshot expired or is unavailable. Restart the query without continuationToken.";

struct Snapshot {
    id: String,
    key: String,
    created: Instant,
    bytes: usize,
    envelope: Value,
    matches: Vec<Value>,
}

#[derive(Default)]
pub struct Cache(Mutex<VecDeque<Snapshot>>);

pub fn is_token(token: &str) -> bool {
    token.starts_with("fuzzy:")
}

impl Cache {
    pub fn capture(
        &self,
        key: String,
        envelope: Value,
        matches: Vec<Value>,
        skip: usize,
        take: usize,
    ) -> Value {
        self.capture_at(
            key,
            envelope,
            matches,
            (skip, take),
            Instant::now,
            MAX_BYTES,
        )
    }

    fn capture_at(
        &self,
        key: String,
        mut envelope: Value,
        matches: Vec<Value>,
        (skip, take): (usize, usize),
        clock: impl FnOnce() -> Instant,
        max_bytes: usize,
    ) -> Value {
        if take == 0 {
            envelope["data"]["paging"]["hasMore"] = json!(false);
            hint(&mut envelope, ZERO_PAGE);
            return envelope;
        }
        // The floor describes candidates outside this bounded ranking, not another page.
        envelope["data"]["paging"]["hasMore"] = json!(skip.saturating_add(take) < matches.len());
        envelope["meta"]
            .as_object_mut()
            .unwrap()
            .remove("pageIdentity");
        if envelope["data"]["paging"]["totalIsFloor"] == true {
            hint(
                &mut envelope,
                "This fuzzy ranking has a candidate or time limit. Narrow the scope for results outside this snapshot.",
            );
        }
        if envelope["meta"]["partial"] == true {
            envelope["data"]["paging"]["hasMore"] = json!(false);
            hint(
                &mut envelope,
                "The fuzzy index is incomplete. Retry without continuationToken after the index is ready.",
            );
            return envelope;
        }
        if envelope["data"]["paging"]["hasMore"] != true {
            return envelope;
        }
        let bytes = serde_json::to_vec(&matches)
            .unwrap()
            .len()
            .saturating_add(serde_json::to_vec(&envelope).unwrap().len())
            .saturating_add(key.len());
        if bytes > max_bytes {
            envelope["data"]["paging"]["hasMore"] = json!(false);
            hint(
                &mut envelope,
                "The fuzzy snapshot exceeds the cache limit. Narrow the scope to continue.",
            );
            return envelope;
        }
        // The template contains no duplicate copy of the result set.
        let mut template = envelope.clone();
        template["data"]["matches"] = json!([]);
        let mut cache = self.0.lock().unwrap_or_else(|e| e.into_inner());
        // Creation time and insertion order share the same lock.
        let now = clock();
        let snapshot = Snapshot {
            id: uuid::Uuid::new_v4().to_string(),
            key,
            created: now,
            bytes,
            envelope: template,
            matches,
        };
        let page = snapshot.page(skip, take);
        cache.retain(|s| now.duration_since(s.created) < TTL);
        while cache.len() >= MAX_ENTRIES
            || cache
                .iter()
                .map(|s| s.bytes)
                .sum::<usize>()
                .saturating_add(bytes)
                > max_bytes
        {
            cache.pop_front();
        }
        cache.push_back(snapshot);
        page
    }

    pub fn resume(&self, token: &str, key: &str, take: usize) -> Result<Value, &'static str> {
        self.resume_at(token, key, take, Instant::now())
    }

    fn resume_at(
        &self,
        token: &str,
        key: &str,
        take: usize,
        now: Instant,
    ) -> Result<Value, &'static str> {
        if take == 0 {
            return Err(ZERO_PAGE);
        }
        let (id, offset) = token
            .strip_prefix("fuzzy:")
            .and_then(|s| s.split_once(':'))
            .ok_or(RESTART)?;
        let offset: usize = offset.parse().map_err(|_| RESTART)?;
        let mut cache = self.0.lock().unwrap_or_else(|e| e.into_inner());
        cache.retain(|s| now.duration_since(s.created) < TTL);
        let snapshot = cache.iter().find(|s| s.id == id).ok_or(RESTART)?;
        if snapshot.key != key {
            return Err(
                "The fuzzy snapshot belongs to another query or scope. Restart without continuationToken.",
            );
        }
        if offset >= snapshot.matches.len() {
            return Err(RESTART);
        }
        Ok(snapshot.page(offset, take))
    }
}

impl Snapshot {
    fn page(&self, skip: usize, take: usize) -> Value {
        let mut envelope = self.envelope.clone();
        let window: Vec<_> = self.matches.iter().skip(skip).take(take).cloned().collect();
        let next = skip.saturating_add(window.len());
        let has_more = next < self.matches.len();
        envelope["data"]["matches"] = json!(window);
        let paging = &mut envelope["data"]["paging"];
        paging["skip"] = json!(skip);
        paging["take"] = json!(take);
        paging["returned"] = json!(window.len());
        paging["hasMore"] = json!(has_more);
        envelope["data"]["continuationToken"] = if has_more {
            json!(format!("fuzzy:{}:{next}", self.id))
        } else {
            Value::Null
        };
        envelope["meta"]["pageIdentity"] = json!(format!("fuzzy:{}", self.id));
        envelope
    }
}

fn hint(envelope: &mut Value, message: &str) {
    envelope["data"]["hints"]
        .as_array_mut()
        .unwrap()
        .push(json!(message));
}

#[cfg(test)]
mod tests {
    use super::*;
    fn envelope() -> Value {
        json!({"success":true,"error":null,"meta":{"durationMs":1,"partial":false},
            "data":{"matches":[],"hints":[],"paging":{"total":3,"returned":1,"totalIsFloor":false},"continuationToken":null}})
    }
    fn matches() -> Vec<Value> {
        (0..3).map(|i| json!({"path":format!("{i}.rs")})).collect()
    }
    fn token(value: &Value) -> &str {
        value["data"]["continuationToken"].as_str().unwrap()
    }

    #[test]
    fn separate_queries_keep_independent_immutable_pages() {
        let cache = Cache::default();
        let first = cache.capture("same".into(), envelope(), matches(), 0, 1);
        let changed = cache.capture(
            "same".into(),
            envelope(),
            vec![json!({"path":"new.rs"}); 3],
            0,
            1,
        );
        assert_ne!(token(&first), token(&changed));
        let last = cache.resume(token(&first), "same", 2).unwrap();
        assert_eq!(
            last["data"]["matches"],
            json!([{"path":"1.rs"},{"path":"2.rs"}])
        );
        assert_eq!(last["meta"]["pageIdentity"], first["meta"]["pageIdentity"]);
        assert!(last["data"]["continuationToken"].is_null());
        assert_eq!(last["data"]["paging"]["hasMore"], false);
        assert_eq!(cache.resume(token(&first), "same", 2).unwrap(), last);
        assert!(cache.resume(token(&first), "other query", 1).is_err());
        assert!(Cache::default().resume(token(&first), "same", 1).is_err());
    }

    #[test]
    fn expiry_is_absolute_and_reads_do_not_extend_it() {
        let cache = Cache::default();
        let now = Instant::now();
        let first = cache.capture_at("q".into(), envelope(), matches(), (0, 1), || now, MAX_BYTES);
        assert!(
            cache
                .resume_at(token(&first), "q", 1, now + TTL - Duration::from_secs(1))
                .is_ok()
        );
        assert!(cache.resume_at(token(&first), "q", 1, now + TTL).is_err());
    }

    #[test]
    fn byte_limit_evicts_old_snapshots_and_rejects_oversized_ones() {
        let cache = Cache::default();
        let first = cache.capture("q".into(), envelope(), matches(), 0, 1);
        let budget = cache.0.lock().unwrap()[0].bytes;
        let second = cache.capture_at(
            "q".into(),
            envelope(),
            matches(),
            (0, 1),
            Instant::now,
            budget,
        );
        assert!(cache.resume(token(&first), "q", 1).is_err());
        assert!(cache.resume(token(&second), "q", 1).is_ok());
        let too_big = cache.capture_at("q".into(), envelope(), matches(), (0, 1), Instant::now, 1);
        assert!(too_big["data"]["continuationToken"].is_null());
        assert_eq!(too_big["data"]["paging"]["hasMore"], false);
        assert!(!too_big["data"]["hints"].as_array().unwrap().is_empty());
    }

    #[test]
    fn a_zero_page_limit_cannot_create_a_self_repeating_token() {
        let cache = Cache::default();
        let zero = cache.capture("q".into(), envelope(), matches(), 0, 0);
        assert!(zero["data"]["continuationToken"].is_null());
        assert_eq!(zero["data"]["paging"]["hasMore"], false);
        let first = cache.capture("q".into(), envelope(), matches(), 0, 1);
        assert_eq!(cache.resume(token(&first), "q", 0).unwrap_err(), ZERO_PAGE);
    }

    #[test]
    fn creation_time_is_assigned_under_the_insertion_lock() {
        let cache = Cache::default();
        cache.capture_at(
            "q".into(),
            envelope(),
            matches(),
            (0, 1),
            || {
                assert!(matches!(
                    cache.0.try_lock(),
                    Err(std::sync::TryLockError::WouldBlock)
                ));
                Instant::now()
            },
            MAX_BYTES,
        );
    }

    #[test]
    fn entry_limit_evicts_the_oldest_snapshot() {
        let cache = Cache::default();
        let first = cache.capture("q".into(), envelope(), matches(), 0, 1);
        for _ in 0..MAX_ENTRIES {
            cache.capture("q".into(), envelope(), matches(), 0, 1);
        }
        assert_eq!(cache.0.lock().unwrap().len(), MAX_ENTRIES);
        assert!(cache.resume(token(&first), "q", 1).is_err());
    }

    #[test]
    fn partial_indexes_and_exhausted_candidate_floors_have_no_continuation() {
        let cache = Cache::default();
        let mut partial = envelope();
        partial["meta"]["partial"] = json!(true);
        assert!(
            cache.capture("q".into(), partial, matches(), 0, 1)["data"]["continuationToken"]
                .is_null()
        );
        let mut floor = envelope();
        floor["data"]["paging"]["totalIsFloor"] = json!(true);
        let first = cache.capture("q".into(), floor, matches(), 0, 1);
        let last = cache.resume(token(&first), "q", 10).unwrap();
        assert_eq!(last["data"]["paging"]["totalIsFloor"], true);
        assert_eq!(last["data"]["paging"]["hasMore"], false);
        assert!(last["data"]["continuationToken"].is_null());
    }
}
