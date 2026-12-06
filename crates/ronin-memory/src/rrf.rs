//! Reciprocal rank fusion: `score(d) = Σ weight_i / (k + rank_i(d))`.
//!
//! RRF uses ranks only, so BM25 scores and cosine similarities never have to be put on one scale.

use std::collections::HashMap;

use ronin_core::ids::MemoryId;

/// The constant from Cormack et al. (2009). Larger values flatten the advantage of top ranks.
pub const DEFAULT_K: f64 = 60.0;

#[derive(Debug, Clone, PartialEq)]
pub struct Fused {
    pub id: MemoryId,
    pub score: f64,
    /// 1-based rank in each input list, `None` where the list did not contain it.
    pub ranks: Vec<Option<u32>>,
}

/// `lists` are `(weight, ids best-first)`. Duplicates within a list count once, at their best
/// rank. Ties are broken by best rank, then id, so output is deterministic.
pub fn fuse(lists: &[(f64, Vec<MemoryId>)], k: f64) -> Vec<Fused> {
    let mut by_id: HashMap<MemoryId, Fused> = HashMap::new();
    for (list_index, (weight, ids)) in lists.iter().enumerate() {
        let mut rank = 0u32;
        for id in ids {
            let entry = by_id.entry(*id).or_insert_with(|| Fused {
                id: *id,
                score: 0.0,
                ranks: vec![None; lists.len()],
            });
            if entry.ranks[list_index].is_some() {
                continue;
            }
            rank += 1;
            entry.ranks[list_index] = Some(rank);
            entry.score += weight / (k + f64::from(rank));
        }
    }
    let best = |f: &Fused| f.ranks.iter().flatten().min().copied().unwrap_or(u32::MAX);
    let mut fused: Vec<Fused> = by_id.into_values().collect();
    fused.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then(best(a).cmp(&best(b)))
            .then(a.id.cmp(&b.id))
    });
    fused
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agreement_beats_a_single_first_place() {
        let (a, b, c) = (MemoryId::new(), MemoryId::new(), MemoryId::new());
        // `b` is second in both lists; `a` and `c` each win one list and are absent from the other.
        let fused = fuse(&[(1.0, vec![a, b]), (1.0, vec![c, b])], DEFAULT_K);
        assert_eq!(fused[0].id, b);
        assert_eq!(fused[0].ranks, vec![Some(2), Some(2)]);
        assert!((fused[0].score - 2.0 / 62.0).abs() < 1e-12);
    }

    #[test]
    fn weights_and_duplicates() {
        let (a, b) = (MemoryId::new(), MemoryId::new());
        let fused = fuse(&[(2.0, vec![a, a, b]), (1.0, vec![b])], DEFAULT_K);
        let a_hit = fused.iter().find(|f| f.id == a).unwrap();
        assert_eq!(a_hit.ranks, vec![Some(1), None]);
        let b_hit = fused.iter().find(|f| f.id == b).unwrap();
        assert_eq!(
            b_hit.ranks,
            vec![Some(2), Some(1)],
            "duplicate `a` did not push `b` down"
        );
    }

    #[test]
    fn empty_lists() {
        assert!(fuse(&[(1.0, vec![]), (1.0, vec![])], DEFAULT_K).is_empty());
    }
}
