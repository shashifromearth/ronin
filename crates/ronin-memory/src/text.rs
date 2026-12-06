//! Tokenisation and BM25 term weighting shared by every lexical backend, so the in-memory index
//! and Qdrant's sparse vectors rank the same text the same way.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

const STOPWORDS: &[&str] = &[
    "a", "an", "and", "are", "as", "at", "be", "by", "for", "from", "has", "have", "i", "in", "is", "it", "its", "of",
    "on", "or", "that", "the", "this", "to", "was", "we", "were", "will", "with", "you",
];

const MAX_TOKEN_LEN: usize = 64;

/// Code-aware tokens. `getUserById`, `get_user_by_id` and `get-user-by-id` all yield `get`,
/// `user`, `by`, `id`, so a question in prose finds an identifier in code. Compound words such as
/// `PROJ-42` or `rate_limit` are also kept whole (`proj-42`), so exact keys still rank first.
pub fn tokenize(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for word in text.split(|c: char| c.is_whitespace() || "()[]{}<>,;:\"'`|=!?*&^%$@~+".contains(c)) {
        let word = word.trim_matches(|c: char| !c.is_alphanumeric());
        if word.is_empty() {
            continue;
        }
        let parts = split_identifier(word);
        if parts.len() > 1 {
            let compound = word.to_lowercase();
            if compound.len() <= MAX_TOKEN_LEN {
                out.push(compound);
            }
        }
        out.extend(parts.into_iter().filter(|p| keep(p)));
    }
    out
}

fn keep(token: &str) -> bool {
    let len = token.chars().count();
    (2..=MAX_TOKEN_LEN).contains(&len) && !STOPWORDS.contains(&token)
}

/// Splits on non-alphanumerics and camelCase boundaries, keeping acronyms together:
/// `HTTPServerError` → `http`, `server`, `error`.
fn split_identifier(word: &str) -> Vec<String> {
    let chars: Vec<char> = word.chars().collect();
    let mut parts = Vec::new();
    let mut current = String::new();
    for (i, &c) in chars.iter().enumerate() {
        if !c.is_alphanumeric() {
            if !current.is_empty() {
                parts.push(std::mem::take(&mut current));
            }
            continue;
        }
        if c.is_uppercase() && !current.is_empty() {
            let prev = chars[i - 1];
            let next_lower = chars.get(i + 1).is_some_and(|n| n.is_lowercase());
            if prev.is_lowercase() || prev.is_ascii_digit() || (prev.is_uppercase() && next_lower) {
                parts.push(std::mem::take(&mut current));
            }
        }
        current.extend(c.to_lowercase());
    }
    if !current.is_empty() {
        parts.push(current);
    }
    parts
}

/// FNV-1a. Stable across processes and releases, which a sparse vector index needs.
pub fn term_id(token: &str) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for byte in token.bytes() {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Bm25Params {
    pub k1: f32,
    pub b: f32,
    /// Expected tokens per document. Backends without corpus statistics (Qdrant sparse vectors)
    /// normalise length against this instead of the true average.
    pub avg_doc_len: f32,
}

impl Default for Bm25Params {
    fn default() -> Self {
        Self {
            k1: 1.2,
            b: 0.75,
            avg_doc_len: 200.0,
        }
    }
}

impl Bm25Params {
    /// The term-frequency half of BM25. The IDF half is applied by whoever has corpus statistics.
    pub fn tf_weight(&self, tf: f32, doc_len: f32, avg_doc_len: f32) -> f32 {
        let norm = 1.0 - self.b + self.b * doc_len / avg_doc_len.max(1.0);
        tf * (self.k1 + 1.0) / (tf + self.k1 * norm)
    }
}

/// Sparse document vector: BM25 TF weight per hashed term. Indices are unique and sorted.
pub fn doc_sparse(text: &str, params: &Bm25Params) -> (Vec<u32>, Vec<f32>) {
    let tokens = tokenize(text);
    let doc_len = tokens.len() as f32;
    let mut tf: BTreeMap<u32, f32> = BTreeMap::new();
    for token in &tokens {
        *tf.entry(term_id(token)).or_default() += 1.0;
    }
    tf.into_iter()
        .map(|(id, n)| (id, params.tf_weight(n, doc_len, params.avg_doc_len)))
        .unzip()
}

/// Sparse query vector: weight 1 per distinct term, so the score is the IDF-weighted sum.
pub fn query_sparse(text: &str) -> (Vec<u32>, Vec<f32>) {
    let ids: BTreeMap<u32, f32> = tokenize(text).iter().map(|t| (term_id(t), 1.0)).collect();
    ids.into_iter().unzip()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_identifiers_every_way() {
        for s in ["getUserById", "get_user_by_id", "get-user-by-id", "GetUserByID"] {
            let toks = tokenize(s);
            for want in ["get", "user", "id"] {
                assert!(toks.contains(&want.to_string()), "{s}: {toks:?}");
            }
            assert!(
                !toks.contains(&"by".to_string()),
                "stopwords are dropped inside identifiers too"
            );
        }
        assert_eq!(split_identifier("HTTPServerError"), vec!["http", "server", "error"]);
    }

    #[test]
    fn keeps_compound_keys_and_drops_noise() {
        let toks = tokenize("What is the status of PROJ-42?");
        assert!(toks.contains(&"proj-42".to_string()));
        assert!(toks.contains(&"proj".to_string()) && toks.contains(&"42".to_string()));
        assert!(!toks.contains(&"the".to_string()) && !toks.contains(&"is".to_string()));
    }

    #[test]
    fn sparse_vectors_are_sorted_and_saturate() {
        let p = Bm25Params::default();
        let (idx, vals) = doc_sparse("limit limit limit rate", &p);
        assert!(idx.windows(2).all(|w| w[0] < w[1]));
        let limit = vals[idx.iter().position(|&i| i == term_id("limit")).unwrap()];
        let rate = vals[idx.iter().position(|&i| i == term_id("rate")).unwrap()];
        assert!(limit > rate && limit < 3.0 * rate, "tf saturates: {limit} vs {rate}");
        assert_eq!(query_sparse("rate rate limit").0.len(), 2);
    }
}
