use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::Result;
use crate::ids::MemoryId;
use crate::memory::{MemoryRecord, MetadataFilter, RecallHit, RecallQuery};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScoredRecord {
    pub record: MemoryRecord,
    pub score: f32,
}

/// Dense retrieval: Qdrant, LanceDB.
#[async_trait]
pub trait VectorStore: Send + Sync {
    /// Idempotent. Fails if the collection exists with a different dimension.
    async fn ensure_collection(&self, dimensions: usize) -> Result<()>;

    /// Every record must carry an embedding. Upserts by `MemoryId`.
    async fn upsert(&self, records: &[MemoryRecord]) -> Result<()>;

    async fn search(&self, vector: &[f32], filter: &MetadataFilter, k: usize) -> Result<Vec<ScoredRecord>>;

    async fn delete(&self, ids: &[MemoryId]) -> Result<()>;
}

/// What modes see: hybrid recall (BM25 + dense + metadata, fused with RRF) behind one call.
#[async_trait]
pub trait Memory: Send + Sync {
    /// Embeds and indexes. Returns the stored ids.
    async fn remember(&self, records: Vec<MemoryRecord>) -> Result<Vec<MemoryId>>;

    async fn recall(&self, query: &RecallQuery) -> Result<Vec<RecallHit>>;
}
