//! Lexical (BM25) retrieval: the half of hybrid recall that finds exact identifiers, ticket keys
//! and error strings that embeddings blur.

use std::collections::HashMap;
use std::sync::RwLock;

use async_trait::async_trait;
use ronin_core::Result;
use ronin_core::ids::MemoryId;
use ronin_core::memory::{MemoryRecord, MetadataFilter};
use ronin_core::traits::memory::ScoredRecord;

use crate::text::{Bm25Params, tokenize};

#[async_trait]
pub trait LexicalIndex: Send + Sync {
    /// Indexes by `MemoryId`; re-indexing an id replaces it. Backends that share storage with the
    /// vector store (Qdrant) require the point to exist already.
    async fn index(&self, records: &[MemoryRecord]) -> Result<()>;

    async fn search(&self, query: &str, filter: &MetadataFilter, k: usize) -> Result<Vec<ScoredRecord>>;

    async fn delete(&self, ids: &[MemoryId]) -> Result<()>;
}

struct Doc {
    record: MemoryRecord,
    tf: HashMap<String, u32>,
    len: u32,
}

#[derive(Default)]
struct State {
    docs: HashMap<MemoryId, Doc>,
    df: HashMap<String, u32>,
    total_len: u64,
}

impl State {
    fn remove(&mut self, id: &MemoryId) {
        if let Some(doc) = self.docs.remove(id) {
            self.total_len -= u64::from(doc.len);
            for term in doc.tf.keys() {
                if let Some(n) = self.df.get_mut(term) {
                    *n -= 1;
                    if *n == 0 {
                        self.df.remove(term);
                    }
                }
            }
        }
    }

    fn insert(&mut self, mut record: MemoryRecord) {
        self.remove(&record.id);
        record.embedding = None;
        let tokens = tokenize(&record.text);
        let mut tf: HashMap<String, u32> = HashMap::new();
        for token in tokens.iter() {
            *tf.entry(token.clone()).or_default() += 1;
        }
        for term in tf.keys() {
            *self.df.entry(term.clone()).or_default() += 1;
        }
        let len = u32::try_from(tokens.len()).unwrap_or(u32::MAX);
        self.total_len += u64::from(len);
        self.docs.insert(record.id, Doc { record, tf, len });
    }
}

/// Exact BM25 over an in-process index, with true corpus statistics. For tests, `--dry-run` and
/// single-user local setups; not persisted.
#[derive(Default)]
pub struct InMemoryLexical {
    params: Bm25Params,
    state: RwLock<State>,
}

impl InMemoryLexical {
    pub fn new(params: Bm25Params) -> Self {
        Self {
            params,
            state: RwLock::default(),
        }
    }

    pub fn len(&self) -> usize {
        self.state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .docs
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[async_trait]
impl LexicalIndex for InMemoryLexical {
    async fn index(&self, records: &[MemoryRecord]) -> Result<()> {
        let mut state = self.state.write().unwrap_or_else(std::sync::PoisonError::into_inner);
        for record in records {
            state.insert(record.clone());
        }
        Ok(())
    }

    async fn search(&self, query: &str, filter: &MetadataFilter, k: usize) -> Result<Vec<ScoredRecord>> {
        let mut terms = tokenize(query);
        terms.sort();
        terms.dedup();
        let state = self.state.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        if terms.is_empty() || state.docs.is_empty() || k == 0 {
            return Ok(Vec::new());
        }
        let n = state.docs.len() as f32;
        let avg_len = state.total_len as f32 / n;
        let idf: Vec<(&String, f32)> = terms
            .iter()
            .filter_map(|t| {
                state
                    .df
                    .get(t)
                    .map(|&df| (t, (1.0 + (n - df as f32 + 0.5) / (df as f32 + 0.5)).ln()))
            })
            .collect();

        let mut scored: Vec<ScoredRecord> = state
            .docs
            .values()
            .filter(|d| filter.matches(&d.record))
            .filter_map(|d| {
                let score: f32 = idf
                    .iter()
                    .filter_map(|(term, idf)| {
                        d.tf.get(*term)
                            .map(|&tf| idf * self.params.tf_weight(tf as f32, d.len as f32, avg_len))
                    })
                    .sum();
                (score > 0.0).then(|| ScoredRecord {
                    record: d.record.clone(),
                    score,
                })
            })
            .collect();
        scored.sort_by(|a, b| b.score.total_cmp(&a.score).then(a.record.id.cmp(&b.record.id)));
        scored.truncate(k);
        Ok(scored)
    }

    async fn delete(&self, ids: &[MemoryId]) -> Result<()> {
        let mut state = self.state.write().unwrap_or_else(std::sync::PoisonError::into_inner);
        for id in ids {
            state.remove(id);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ronin_core::memory::MemoryKind;

    fn rec(text: &str) -> MemoryRecord {
        MemoryRecord::new(MemoryKind::Code, text)
    }

    #[tokio::test]
    async fn ranks_rare_terms_higher_and_reindexes() {
        let idx = InMemoryLexical::default();
        let rare = rec("fn check_rate_limit(ip: IpAddr) -> bool");
        let common = rec("fn handle(req: Request) -> Response // handle the request");
        let other = rec("fn render(req: Request) -> Html");
        idx.index(&[rare.clone(), common.clone(), other]).await.unwrap();

        let hits = idx
            .search("rate limit request", &MetadataFilter::default(), 10)
            .await
            .unwrap();
        assert_eq!(hits[0].record.id, rare.id, "the rare terms win");

        let mut edited = rare.clone();
        edited.text = "fn unrelated()".into();
        idx.index(&[edited]).await.unwrap();
        assert_eq!(idx.len(), 3);
        let hits = idx.search("rate limit", &MetadataFilter::default(), 10).await.unwrap();
        assert!(hits.iter().all(|h| h.record.id != rare.id));

        idx.delete(&[common.id]).await.unwrap();
        assert_eq!(idx.len(), 2);
    }

    #[tokio::test]
    async fn applies_the_filter() {
        let idx = InMemoryLexical::default();
        let mut a = rec("PROJ-42 rate limit");
        a.metadata.task_key = Some("PROJ-42".into());
        let b = rec("PROJ-7 rate limit");
        idx.index(&[a.clone(), b]).await.unwrap();
        let filter = MetadataFilter {
            task_key: Some("PROJ-42".into()),
            ..Default::default()
        };
        let hits = idx.search("rate limit", &filter, 10).await.unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].record.id, a.id);
    }
}
