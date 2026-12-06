//! Brute-force cosine vector store for tests, `--dry-run` and small local setups.

use std::collections::HashMap;
use std::sync::RwLock;

use async_trait::async_trait;
use ronin_core::ids::MemoryId;
use ronin_core::memory::{MemoryRecord, MetadataFilter};
use ronin_core::traits::memory::{ScoredRecord, VectorStore};
use ronin_core::{Result, RoninError};

#[derive(Default)]
struct State {
    dimensions: Option<usize>,
    records: HashMap<MemoryId, MemoryRecord>,
}

#[derive(Default)]
pub struct InMemoryVectorStore {
    state: RwLock<State>,
}

impl InMemoryVectorStore {
    pub fn new() -> Self {
        Self::default()
    }
}

fn cosine(a: &[f32], b: &[f32]) -> f32 {
    let dot: f32 = a.iter().zip(b).map(|(x, y)| x * y).sum();
    let na = a.iter().map(|x| x * x).sum::<f32>().sqrt();
    let nb = b.iter().map(|x| x * x).sum::<f32>().sqrt();
    if na == 0.0 || nb == 0.0 { 0.0 } else { dot / (na * nb) }
}

#[async_trait]
impl VectorStore for InMemoryVectorStore {
    async fn ensure_collection(&self, dimensions: usize) -> Result<()> {
        let mut state = self.state.write().unwrap_or_else(std::sync::PoisonError::into_inner);
        match state.dimensions {
            Some(d) if d != dimensions => Err(RoninError::Config(format!(
                "vector store holds {d}-dimensional embeddings; the embedder produces {dimensions}"
            ))),
            _ => {
                state.dimensions = Some(dimensions);
                Ok(())
            }
        }
    }

    async fn upsert(&self, records: &[MemoryRecord]) -> Result<()> {
        let mut state = self.state.write().unwrap_or_else(std::sync::PoisonError::into_inner);
        for record in records {
            let embedding = record
                .embedding
                .as_ref()
                .ok_or_else(|| RoninError::invalid_input(format!("memory {} has no embedding", record.id)))?;
            if let Some(d) = state.dimensions
                && embedding.len() != d
            {
                return Err(RoninError::invalid_input(format!(
                    "memory {} has {} dimensions, expected {d}",
                    record.id,
                    embedding.len()
                )));
            }
            state.records.insert(record.id, record.clone());
        }
        Ok(())
    }

    async fn search(&self, vector: &[f32], filter: &MetadataFilter, k: usize) -> Result<Vec<ScoredRecord>> {
        let state = self.state.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut scored: Vec<ScoredRecord> = state
            .records
            .values()
            .filter(|r| filter.matches(r))
            .filter_map(|r| {
                let score = cosine(vector, r.embedding.as_deref()?);
                let mut record = r.clone();
                record.embedding = None;
                Some(ScoredRecord { record, score })
            })
            .collect();
        scored.sort_by(|a, b| b.score.total_cmp(&a.score).then(a.record.id.cmp(&b.record.id)));
        scored.truncate(k);
        Ok(scored)
    }

    async fn delete(&self, ids: &[MemoryId]) -> Result<()> {
        let mut state = self.state.write().unwrap_or_else(std::sync::PoisonError::into_inner);
        for id in ids {
            state.records.remove(id);
        }
        Ok(())
    }
}
