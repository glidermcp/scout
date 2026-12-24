//! Paging: glider's shape (`skip`/`take`/`total`/`returned`/`hasMore`)
//! extended with `totalIsFloor` — floored-count state lives here, never
//! encoded into `total` (which stays numeric; scout-architecture.md).
//!
//! Only the **ranked** tiers set it now: fuzzy stops at `limits.fuzzy-pool`
//! and semantic at its own candidate bound, so their totals really are lower
//! bounds. The exhaustive tiers pass `false` always — they used to have a match
//! cap of their own, and now count every match in every file they read.

use serde_json::{Value, json};

pub fn paging_json(
    skip: usize,
    take: usize,
    total: usize,
    total_is_floor: bool,
    returned: usize,
) -> Value {
    json!({
        "skip": skip,
        "take": take,
        "total": total,
        "totalIsFloor": total_is_floor,
        "returned": returned,
        "hasMore": skip + returned < total || total_is_floor,
    })
}

/// Page an in-memory, already-ranked list (the fuzzy path).
pub fn page<T>(items: Vec<T>, skip: usize, take: usize) -> (Vec<T>, usize) {
    let total = items.len();
    let window = items.into_iter().skip(skip).take(take).collect();
    (window, total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paging_fields_and_has_more() {
        let p = paging_json(0, 50, 17, false, 17);
        assert_eq!(p["total"], 17);
        assert_eq!(p["hasMore"], false);
        let p = paging_json(0, 10, 17, false, 10);
        assert_eq!(p["hasMore"], true);
        // A ranked tier's floor still signals more may exist.
        let p = paging_json(0, 50, 20, true, 20);
        assert_eq!(p["hasMore"], true);
        assert_eq!(p["totalIsFloor"], true);
    }

    #[test]
    fn window_paging() {
        let (w, total) = page((0..25).collect::<Vec<_>>(), 10, 10);
        assert_eq!(total, 25);
        assert_eq!(w, (10..20).collect::<Vec<_>>());
    }
}
