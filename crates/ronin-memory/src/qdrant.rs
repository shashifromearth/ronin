//! Qdrant backend. One collection holds two named vectors per point:
//!
//! * `dense`: the embedding (cosine);
//! * `bm25`: a sparse vector of BM25 term-frequency weights, with Qdrant's IDF modifier applying
//!   the inverse-document-frequency half server-side. That makes it true BM25 without a separate
//!   lexical index to keep consistent, and every Ronin process (CLI, API, scheduler) shares it.
//!
//! Metadata lives in the payload with keyword/integer indexes, so filters run inside Qdrant
//! before ranking, not after.

use async_trait::async_trait;
use qdrant_client::qdrant::{
    Condition, CreateCollectionBuilder, CreateFieldIndexCollectionBuilder, DeletePointsBuilder, Distance, FieldType,
    Filter, Modifier, NamedVectors, PointId, PointStruct, PointVectors, PointsIdsList, Query, QueryPointsBuilder,
    Range, ScoredPoint, SparseVectorParamsBuilder, SparseVectorsConfigBuilder, UpdatePointVectorsBuilder,
    UpsertPointsBuilder, Vector, VectorInput, VectorParamsBuilder, VectorsConfigBuilder,
};
use qdrant_client::{Payload, Qdrant, QdrantError};
use ronin_core::ids::MemoryId;
use ronin_core::memory::{MemoryRecord, MetadataFilter};
use ronin_core::secret::{Redactor, Secret};
use ronin_core::traits::memory::{ScoredRecord, VectorStore};
use ronin_core::{Result, RoninError};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::lexical::LexicalIndex;
use crate::text::{Bm25Params, doc_sparse, query_sparse};

const DENSE: &str = "dense";
const SPARSE: &str = "bm25";

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct QdrantConfig {
    /// gRPC endpoint, usually port 6334.
    pub url: String,
    pub collection: String,
    pub api_key: Option<Secret>,
    pub timeout_secs: u64,
    pub bm25: Bm25Params,
}

impl Default for QdrantConfig {
    fn default() -> Self {
        Self {
            url: "http://localhost:6334".into(),
            collection: "ronin_memory".into(),
            api_key: None,
            timeout_secs: 10,
            bm25: Bm25Params::default(),
        }
    }
}

pub struct QdrantMemory {
    client: Qdrant,
    config: QdrantConfig,
    redactor: Redactor,
}

impl QdrantMemory {
    /// Builds the client. The connection is made lazily on first use.
    pub fn connect(config: QdrantConfig) -> Result<Self> {
        let mut builder = Qdrant::from_url(&config.url).timeout(std::time::Duration::from_secs(config.timeout_secs));
        let mut redactor = Redactor::new();
        if let Some(key) = &config.api_key {
            builder = builder.api_key(key.expose().to_string());
            redactor.add_secret(key);
        }
        let client = builder
            .build()
            .map_err(|e| RoninError::Config(format!("qdrant client: {}", redactor.scrub(&e.to_string()))))?;
        Ok(Self {
            client,
            config,
            redactor,
        })
    }

    fn error(&self, e: QdrantError) -> RoninError {
        // Unavailable, DeadlineExceeded, ResourceExhausted, Aborted: the server, not the request.
        let retryable = match &e {
            QdrantError::ResponseError { status } => matches!(status.code() as i32, 4 | 8 | 10 | 14),
            QdrantError::ResourceExhaustedError { .. } => true,
            _ => false,
        };
        RoninError::Provider {
            provider: "qdrant".into(),
            message: self.redactor.scrub(&e.to_string()),
            status: None,
            retryable,
        }
    }

    fn collection(&self) -> &str {
        &self.config.collection
    }

    async fn create_payload_indexes(&self) -> Result<()> {
        let fields = [
            ("kind", FieldType::Keyword),
            ("repo", FieldType::Keyword),
            ("task_key", FieldType::Keyword),
            ("run_id", FieldType::Keyword),
            ("author", FieldType::Keyword),
            ("tags", FieldType::Keyword),
            ("created_ts", FieldType::Integer),
        ];
        for (field, kind) in fields {
            self.client
                .create_field_index(CreateFieldIndexCollectionBuilder::new(self.collection(), field, kind).wait(true))
                .await
                .map_err(|e| self.error(e))?;
        }
        Ok(())
    }
}

fn point_id(id: MemoryId) -> PointId {
    PointId::from(id.as_uuid().to_string())
}

/// Filterable fields at the top level; the full record (minus its embedding) under `record`.
fn payload(record: &MemoryRecord) -> Result<Payload> {
    let m = &record.metadata;
    let mut stored = record.clone();
    stored.embedding = None;
    let mut map = Map::new();
    map.insert("record".into(), serde_json::to_value(&stored)?);
    map.insert("kind".into(), json!(record.kind.as_str()));
    map.insert("tags".into(), json!(m.tags));
    map.insert("created_ts".into(), json!(m.created_at.timestamp_millis()));
    let optional = [
        ("repo", m.repo.clone()),
        ("task_key", m.task_key.clone()),
        ("author", m.author.clone()),
        ("run_id", m.run_id.map(|r| r.as_uuid().to_string())),
    ];
    for (key, value) in optional {
        if let Some(v) = value {
            map.insert(key.into(), Value::String(v));
        }
    }
    Payload::try_from(Value::Object(map))
        .map_err(|e| RoninError::invalid_input(format!("memory {} payload: {e}", record.id)))
}

fn to_filter(filter: &MetadataFilter) -> Option<Filter> {
    let mut must = Vec::new();
    if !filter.kinds.is_empty() {
        must.push(Condition::matches(
            "kind",
            filter.kinds.iter().map(|k| k.as_str().to_string()).collect::<Vec<_>>(),
        ));
    }
    let keywords = [
        ("repo", filter.repo.clone()),
        ("task_key", filter.task_key.clone()),
        ("author", filter.author.clone()),
        ("run_id", filter.run_id.map(|r| r.as_uuid().to_string())),
    ];
    for (field, value) in keywords {
        if let Some(v) = value {
            must.push(Condition::matches(field, v));
        }
    }
    if !filter.tags_any.is_empty() {
        must.push(Condition::matches("tags", filter.tags_any.clone()));
    }
    if let Some(since) = filter.since {
        let range = Range {
            gte: Some(since.timestamp_millis() as f64),
            ..Default::default()
        };
        must.push(Condition::range("created_ts", range));
    }
    (!must.is_empty()).then(|| Filter::must(must))
}

fn to_scored(point: ScoredPoint) -> Result<ScoredRecord> {
    let record = point
        .payload
        .get("record")
        .cloned()
        .map(Value::from)
        .ok_or_else(|| RoninError::provider("qdrant", "point has no `record` payload"))?;
    Ok(ScoredRecord {
        record: serde_json::from_value(record)?,
        score: point.score,
    })
}

impl QdrantMemory {
    async fn query(
        &self,
        input: VectorInput,
        using: &str,
        filter: &MetadataFilter,
        k: usize,
    ) -> Result<Vec<ScoredRecord>> {
        let mut request = QueryPointsBuilder::new(self.collection())
            .query(Query::new_nearest(input))
            .using(using)
            .limit(k as u64)
            .with_payload(true);
        if let Some(f) = to_filter(filter) {
            request = request.filter(f);
        }
        let response = self.client.query(request).await.map_err(|e| self.error(e))?;
        response.result.into_iter().map(to_scored).collect()
    }
}

#[async_trait]
impl VectorStore for QdrantMemory {
    /// Creates the collection with both named vectors and the payload indexes. Safe to call from
    /// several processes at once. An existing collection is used as-is: changing embedding models
    /// means a new collection name.
    async fn ensure_collection(&self, dimensions: usize) -> Result<()> {
        let exists = self
            .client
            .collection_exists(self.collection())
            .await
            .map_err(|e| self.error(e))?;
        if exists {
            return Ok(());
        }
        let mut dense = VectorsConfigBuilder::default();
        dense.add_named_vector_params(DENSE, VectorParamsBuilder::new(dimensions as u64, Distance::Cosine));
        let mut sparse = SparseVectorsConfigBuilder::default();
        sparse.add_named_vector_params(
            SPARSE,
            SparseVectorParamsBuilder::default().modifier(Modifier::Idf as i32),
        );
        let created = self
            .client
            .create_collection(
                CreateCollectionBuilder::new(self.collection())
                    .vectors_config(dense)
                    .sparse_vectors_config(sparse),
            )
            .await;
        if let Err(e) = created {
            // Another process may have won the race.
            if !self.client.collection_exists(self.collection()).await.unwrap_or(false) {
                return Err(self.error(e));
            }
        }
        self.create_payload_indexes().await
    }

    async fn upsert(&self, records: &[MemoryRecord]) -> Result<()> {
        if records.is_empty() {
            return Ok(());
        }
        let points = records
            .iter()
            .map(|r| {
                let embedding = r
                    .embedding
                    .clone()
                    .ok_or_else(|| RoninError::invalid_input(format!("memory {} has no embedding", r.id)))?;
                let vectors = NamedVectors::default().add_vector(DENSE, Vector::new_dense(embedding));
                Ok(PointStruct::new(point_id(r.id), vectors, payload(r)?))
            })
            .collect::<Result<Vec<_>>>()?;
        self.client
            .upsert_points(UpsertPointsBuilder::new(self.collection(), points).wait(true))
            .await
            .map_err(|e| self.error(e))?;
        Ok(())
    }

    async fn search(&self, vector: &[f32], filter: &MetadataFilter, k: usize) -> Result<Vec<ScoredRecord>> {
        self.query(VectorInput::new_dense(vector.to_vec()), DENSE, filter, k)
            .await
    }

    async fn delete(&self, ids: &[MemoryId]) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let ids: Vec<PointId> = ids.iter().copied().map(point_id).collect();
        self.client
            .delete_points(
                DeletePointsBuilder::new(self.collection())
                    .points(PointsIdsList::from(ids))
                    .wait(true),
            )
            .await
            .map_err(|e| self.error(e))?;
        Ok(())
    }
}

#[async_trait]
impl LexicalIndex for QdrantMemory {
    /// Writes only the `bm25` vector, leaving `dense` and the payload intact.
    async fn index(&self, records: &[MemoryRecord]) -> Result<()> {
        if records.is_empty() {
            return Ok(());
        }
        let points: Vec<PointVectors> = records
            .iter()
            .map(|r| {
                let (indices, values) = doc_sparse(&r.text, &self.config.bm25);
                PointVectors {
                    id: Some(point_id(r.id)),
                    vectors: Some(
                        NamedVectors::default()
                            .add_vector(SPARSE, Vector::new_sparse(indices, values))
                            .into(),
                    ),
                }
            })
            .collect();
        self.client
            .update_vectors(UpdatePointVectorsBuilder::new(self.collection(), points).wait(true))
            .await
            .map_err(|e| self.error(e))?;
        Ok(())
    }

    async fn search(&self, query: &str, filter: &MetadataFilter, k: usize) -> Result<Vec<ScoredRecord>> {
        let (indices, values) = query_sparse(query);
        if indices.is_empty() {
            return Ok(Vec::new());
        }
        self.query(VectorInput::new_sparse(indices, values), SPARSE, filter, k)
            .await
    }

    async fn delete(&self, ids: &[MemoryId]) -> Result<()> {
        VectorStore::delete(self, ids).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};
    use ronin_core::ids::RunId;
    use ronin_core::memory::MemoryKind;

    #[test]
    fn payload_round_trips_the_record() {
        let mut r = MemoryRecord::new(MemoryKind::PullRequest, "PR #17");
        r.metadata.task_key = Some("PROJ-42".into());
        r.metadata.run_id = Some(RunId::new());
        r.metadata.tags = vec!["ci".into()];
        r.embedding = Some(vec![0.1, 0.2]);
        let p = payload(&r).unwrap();
        let point = ScoredPoint {
            payload: p.into(),
            score: 0.5,
            ..Default::default()
        };
        let back = to_scored(point).unwrap();
        r.embedding = None;
        assert_eq!(back.record, r);
        assert_eq!(back.score, 0.5);
    }

    #[test]
    fn empty_filter_is_none_and_fields_become_conditions() {
        assert!(to_filter(&MetadataFilter::default()).is_none());
        let f = MetadataFilter {
            kinds: vec![MemoryKind::Code],
            task_key: Some("PROJ-42".into()),
            tags_any: vec!["ci".into()],
            since: Some(Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap()),
            ..Default::default()
        };
        assert_eq!(to_filter(&f).unwrap().must.len(), 4);
    }
}
