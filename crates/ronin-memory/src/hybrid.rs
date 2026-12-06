//! [`HybridMemory`]: the core `Memory` trait over dense + BM25 retrieval, fused with RRF.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use ronin_core::ids::MemoryId;
use ronin_core::memory::{MemoryRecord, RecallHit, RecallQuery};
use ronin_core::traits::llm::LlmProvider;
use ronin_core::traits::memory::{Memory, ScoredRecord, VectorStore};
use ronin_core::{Result, RoninError};
use serde::{Deserialize, Serialize};
use tokio::sync::OnceCell;

use crate::lexical::{InMemoryLexical, LexicalIndex};
use crate::rrf::{DEFAULT_K, fuse};
use crate::vector::InMemoryVectorStore;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct HybridConfig {
    pub rrf_k: f64,
    pub dense_weight: f64,
    pub lexical_weight: f64,
    /// Each retriever returns `max(k * candidate_multiplier, min_candidates)` before fusion, so a
    /// record ranked moderately by both can still surface.
    pub candidate_multiplier: usize,
    pub min_candidates: usize,
    pub embed_batch: usize,
}

impl Default for HybridConfig {
    fn default() -> Self {
        Self {
            rrf_k: DEFAULT_K,
            dense_weight: 1.0,
            lexical_weight: 1.0,
            candidate_multiplier: 4,
            min_candidates: 20,
            embed_batch: 64,
        }
    }
}

pub struct HybridMemory {
    embedder: Arc<dyn LlmProvider>,
    vectors: Arc<dyn VectorStore>,
    lexical: Arc<dyn LexicalIndex>,
    config: HybridConfig,
    ready: OnceCell<()>,
}

impl HybridMemory {
    /// With Qdrant, pass the same `QdrantMemory` as both `vectors` and `lexical`.
    pub fn new(embedder: Arc<dyn LlmProvider>, vectors: Arc<dyn VectorStore>, lexical: Arc<dyn LexicalIndex>) -> Self {
        Self {
            embedder,
            vectors,
            lexical,
            config: HybridConfig::default(),
            ready: OnceCell::new(),
        }
    }

    /// Everything in process: for tests, `--dry-run` and trying Ronin without infrastructure.
    pub fn in_memory(embedder: Arc<dyn LlmProvider>) -> Self {
        Self::new(
            embedder,
            Arc::new(InMemoryVectorStore::new()),
            Arc::new(InMemoryLexical::default()),
        )
    }

    #[must_use]
    pub fn with_config(mut self, config: HybridConfig) -> Self {
        self.config = config;
        self
    }

    /// Dense retrieval needs an embedder; without one (e.g. Claude only) memory is keyword-only,
    /// and an index built earlier with embeddings is left as it is.
    fn dense_enabled(&self) -> bool {
        self.embedder.embedding_dimensions() > 0
    }

    async fn ensure_ready(&self) -> Result<()> {
        self.ready
            .get_or_try_init(|| async {
                self.vectors
                    .ensure_collection(self.embedder.embedding_dimensions())
                    .await
            })
            .await
            .map(|_| ())
    }

    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        let mut out = Vec::with_capacity(texts.len());
        for batch in texts.chunks(self.config.embed_batch.max(1)) {
            let vectors = self.embedder.embed(batch).await?;
            if vectors.len() != batch.len() {
                return Err(RoninError::provider(
                    self.embedder.kind().as_str(),
                    format!("asked for {} embeddings, got {}", batch.len(), vectors.len()),
                ));
            }
            out.extend(vectors);
        }
        Ok(out)
    }

    async fn dense(&self, query: &RecallQuery, candidates: usize) -> Result<Vec<ScoredRecord>> {
        if !self.dense_enabled() {
            return Ok(Vec::new());
        }
        self.ensure_ready().await?;
        let vector = self
            .embed(std::slice::from_ref(&query.text))
            .await?
            .pop()
            .unwrap_or_default();
        self.vectors.search(&vector, &query.filter, candidates).await
    }
}

#[async_trait]
impl Memory for HybridMemory {
    async fn remember(&self, mut records: Vec<MemoryRecord>) -> Result<Vec<MemoryId>> {
        if records.is_empty() {
            return Ok(Vec::new());
        }
        let embedded = if self.dense_enabled() {
            self.ensure_ready().await?;
            let texts: Vec<String> = records.iter().map(|r| r.text.clone()).collect();
            self.embed(&texts).await
        } else {
            Err(RoninError::Unsupported("no embeddings provider".into()))
        };
        match embedded {
            Ok(embeddings) => {
                for (record, embedding) in records.iter_mut().zip(embeddings) {
                    record.embedding = Some(embedding);
                }
                // Vector first: backends that share storage index lexically onto the existing point.
                self.vectors.upsert(&records).await?;
            }
            // No embeddings provider (e.g. Claude only): keyword recall still works.
            Err(RoninError::Unsupported(why)) => {
                tracing::debug!(%why, "storing memory for keyword recall only");
            }
            Err(e) => return Err(e),
        }
        self.lexical.index(&records).await?;
        Ok(records.iter().map(|r| r.id).collect())
    }

    /// One retriever failing degrades recall instead of failing it: a status answer from BM25
    /// alone beats no answer. Both failing is an error.
    async fn recall(&self, query: &RecallQuery) -> Result<Vec<RecallHit>> {
        if query.k == 0 || query.text.trim().is_empty() {
            return Ok(Vec::new());
        }
        let candidates = (query.k * self.config.candidate_multiplier).max(self.config.min_candidates);
        let (dense, lexical) = tokio::join!(
            self.dense(query, candidates),
            self.lexical.search(&query.text, &query.filter, candidates)
        );
        let (dense, lexical) = match (dense, lexical) {
            (Err(d), Err(l)) => {
                tracing::warn!(error = %l, "lexical recall failed");
                return Err(d);
            }
            (Err(e), Ok(l)) => {
                tracing::warn!(error = %e, "dense recall failed; using BM25 only");
                (Vec::new(), l)
            }
            (Ok(d), Err(e)) => {
                tracing::warn!(error = %e, "lexical recall failed; using dense only");
                (d, Vec::new())
            }
            (Ok(d), Ok(l)) => (d, l),
        };

        let ids = |hits: &[ScoredRecord]| hits.iter().map(|h| h.record.id).collect::<Vec<_>>();
        let fused = fuse(
            &[
                (self.config.dense_weight, ids(&dense)),
                (self.config.lexical_weight, ids(&lexical)),
            ],
            self.config.rrf_k,
        );
        let mut records: HashMap<MemoryId, MemoryRecord> = HashMap::new();
        for hit in dense.into_iter().chain(lexical) {
            records.entry(hit.record.id).or_insert(hit.record);
        }
        Ok(fused
            .into_iter()
            .filter_map(|f| {
                let mut record = records.remove(&f.id)?;
                record.embedding = None;
                // Backends filter already; this keeps a lax backend from leaking across tasks.
                query.filter.matches(&record).then_some(RecallHit {
                    record,
                    score: f.score,
                    dense_rank: f.ranks[0],
                    lexical_rank: f.ranks[1],
                })
            })
            .take(query.k)
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ronin_core::memory::{MemoryKind, MetadataFilter};
    use ronin_core::mock::MockLlm;

    fn rec(kind: MemoryKind, task: &str, text: &str) -> MemoryRecord {
        let mut r = MemoryRecord::new(kind, text);
        r.metadata.task_key = Some(task.into());
        r
    }

    async fn seeded() -> (HybridMemory, Vec<MemoryRecord>) {
        let memory = HybridMemory::in_memory(Arc::new(MockLlm::new()));
        let records = vec![
            rec(
                MemoryKind::PullRequest,
                "PROJ-42",
                "PR #17 adds a per-IP login rate limit; CI green",
            ),
            rec(
                MemoryKind::RunSummary,
                "PROJ-42",
                "Run blocked: limits touched auth, waiting for approval",
            ),
            rec(MemoryKind::Code, "PROJ-7", "fn export_pdf(report: &Report) -> Vec<u8>"),
            rec(
                MemoryKind::Chat,
                "PROJ-9",
                "standup: the PDF export is slow on large reports",
            ),
        ];
        memory.remember(records.clone()).await.unwrap();
        (memory, records)
    }

    #[tokio::test]
    async fn fuses_both_retrievers() {
        let (memory, records) = seeded().await;
        let hits = memory.recall(&RecallQuery::new("login rate limit PR")).await.unwrap();
        assert_eq!(hits[0].record.id, records[0].id);
        assert!(hits[0].dense_rank.is_some() && hits[0].lexical_rank.is_some());
        assert!(hits[0].record.embedding.is_none());
    }

    #[tokio::test]
    async fn filters_by_task() {
        let (memory, _) = seeded().await;
        let q = RecallQuery::new("pdf export").with_filter(MetadataFilter {
            task_key: Some("PROJ-42".into()),
            ..Default::default()
        });
        let hits = memory.recall(&q).await.unwrap();
        assert!(
            hits.iter()
                .all(|h| h.record.metadata.task_key.as_deref() == Some("PROJ-42"))
        );
    }

    #[tokio::test]
    async fn respects_k_and_empty_queries() {
        let (memory, _) = seeded().await;
        assert_eq!(
            memory
                .recall(&RecallQuery::new("pdf export report").with_k(1))
                .await
                .unwrap()
                .len(),
            1
        );
        assert!(memory.recall(&RecallQuery::new("   ")).await.unwrap().is_empty());
    }

    struct BrokenEmbedder;

    #[async_trait]
    impl LlmProvider for BrokenEmbedder {
        fn kind(&self) -> ronin_core::traits::llm::LlmKind {
            ronin_core::traits::llm::LlmKind::Anthropic
        }
        fn default_model(&self) -> &str {
            "none"
        }
        async fn complete(
            &self,
            _: ronin_core::traits::llm::ChatRequest,
        ) -> Result<ronin_core::traits::llm::ChatResponse> {
            Err(RoninError::Unsupported("complete".into()))
        }
        async fn embed(&self, _: &[String]) -> Result<Vec<Vec<f32>>> {
            Err(RoninError::Unsupported("no embeddings API".into()))
        }
        fn embedding_dimensions(&self) -> usize {
            8
        }
    }

    #[tokio::test]
    async fn falls_back_to_bm25_when_dense_fails() {
        let lexical = Arc::new(InMemoryLexical::default());
        lexical
            .index(&[rec(MemoryKind::Chat, "PROJ-1", "deploy freeze on friday")])
            .await
            .unwrap();
        let memory = HybridMemory::new(Arc::new(BrokenEmbedder), Arc::new(InMemoryVectorStore::new()), lexical);
        let hits = memory.recall(&RecallQuery::new("deploy freeze")).await.unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!((hits[0].dense_rank, hits[0].lexical_rank), (None, Some(1)));
    }

    struct NoEmbedder;

    #[async_trait]
    impl LlmProvider for NoEmbedder {
        fn kind(&self) -> ronin_core::traits::llm::LlmKind {
            ronin_core::traits::llm::LlmKind::Anthropic
        }
        fn default_model(&self) -> &str {
            "none"
        }
        async fn complete(
            &self,
            _: ronin_core::traits::llm::ChatRequest,
        ) -> Result<ronin_core::traits::llm::ChatResponse> {
            Err(RoninError::Unsupported("complete".into()))
        }
        async fn embed(&self, _: &[String]) -> Result<Vec<Vec<f32>>> {
            panic!("never asked to embed when it has no dimensions")
        }
        fn embedding_dimensions(&self) -> usize {
            0
        }
    }

    #[tokio::test]
    async fn a_provider_with_no_embeddings_leaves_an_existing_vector_index_alone() {
        let vectors = Arc::new(InMemoryVectorStore::new());
        vectors.ensure_collection(1536).await.unwrap();
        let memory = HybridMemory::new(Arc::new(NoEmbedder), vectors, Arc::new(InMemoryLexical::default()));
        memory
            .remember(vec![rec(MemoryKind::Chat, "PROJ-3", "switched to Claude for chat")])
            .await
            .unwrap();
        let hits = memory.recall(&RecallQuery::new("switched to Claude")).await.unwrap();
        assert_eq!((hits.len(), hits[0].dense_rank), (1, None));
    }

    #[tokio::test]
    async fn without_an_embedder_memories_are_kept_for_keyword_recall() {
        let memory = HybridMemory::new(
            Arc::new(BrokenEmbedder),
            Arc::new(InMemoryVectorStore::new()),
            Arc::new(InMemoryLexical::default()),
        );
        memory
            .remember(vec![rec(MemoryKind::Chat, "PROJ-2", "release train leaves at noon")])
            .await
            .expect("an embeddings-less provider does not lose memories");
        let hits = memory.recall(&RecallQuery::new("release train")).await.unwrap();
        assert_eq!(hits.len(), 1);
    }
}
