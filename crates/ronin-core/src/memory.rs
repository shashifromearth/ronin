//! Memory records and recall queries, shared by the vector store, the lexical index and the
//! hybrid recall facade in `ronin-memory`.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::ids::{MemoryId, RunId, TaskId};
use crate::time::now;

str_enum! {
    pub enum MemoryKind {
        Code => "code",
        ReasoningTrace => "reasoning_trace",
        PullRequest => "pull_request",
        Chat => "chat",
        RunSummary => "run_summary",
        Task => "task",
        Document => "document",
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryMetadata {
    /// `RepoKey` string, e.g. `github:acme/api`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<TaskId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<RunId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    /// File path for code chunks, URL for PRs and documents.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    pub created_at: DateTime<Utc>,
}

impl Default for MemoryMetadata {
    fn default() -> Self {
        Self {
            repo: None,
            task_key: None,
            task_id: None,
            run_id: None,
            author: None,
            source: None,
            tags: Vec::new(),
            created_at: now(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryRecord {
    pub id: MemoryId,
    pub kind: MemoryKind,
    pub text: String,
    #[serde(default)]
    pub metadata: MemoryMetadata,
    /// Filled in by the memory layer before the record reaches a vector store.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embedding: Option<Vec<f32>>,
}

impl MemoryRecord {
    pub fn new(kind: MemoryKind, text: impl Into<String>) -> Self {
        Self {
            id: MemoryId::new(),
            kind,
            text: text.into(),
            metadata: MemoryMetadata::default(),
            embedding: None,
        }
    }

    #[must_use]
    pub fn with_metadata(mut self, metadata: MemoryMetadata) -> Self {
        self.metadata = metadata;
        self
    }
}

/// Exact-match metadata filter, applied identically by every backend. Empty fields match all.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MetadataFilter {
    pub kinds: Vec<MemoryKind>,
    pub repo: Option<String>,
    pub task_key: Option<String>,
    pub run_id: Option<RunId>,
    pub author: Option<String>,
    /// Matches when the record has at least one of these tags.
    pub tags_any: Vec<String>,
    pub since: Option<DateTime<Utc>>,
}

impl MetadataFilter {
    pub fn matches(&self, record: &MemoryRecord) -> bool {
        let m = &record.metadata;
        let eq = |want: &Option<String>, have: &Option<String>| want.is_none() || want == have;
        (self.kinds.is_empty() || self.kinds.contains(&record.kind))
            && eq(&self.repo, &m.repo)
            && eq(&self.task_key, &m.task_key)
            && eq(&self.author, &m.author)
            && (self.run_id.is_none() || self.run_id == m.run_id)
            && (self.tags_any.is_empty() || self.tags_any.iter().any(|t| m.tags.contains(t)))
            && self.since.is_none_or(|since| m.created_at >= since)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecallQuery {
    pub text: String,
    #[serde(default)]
    pub filter: MetadataFilter,
    #[serde(default = "default_k")]
    pub k: usize,
}

fn default_k() -> usize {
    8
}

impl RecallQuery {
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            filter: MetadataFilter::default(),
            k: default_k(),
        }
    }

    #[must_use]
    pub fn with_filter(mut self, filter: MetadataFilter) -> Self {
        self.filter = filter;
        self
    }

    #[must_use]
    pub fn with_k(mut self, k: usize) -> Self {
        self.k = k;
        self
    }
}

/// One fused result. The per-retriever ranks are kept so a status answer can say why a record
/// was trusted.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecallHit {
    pub record: MemoryRecord,
    pub score: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lexical_rank: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dense_rank: Option<u32>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_matches_on_every_field() {
        let mut r = MemoryRecord::new(MemoryKind::PullRequest, "PR 17");
        r.metadata.repo = Some("github:acme/api".into());
        r.metadata.task_key = Some("PROJ-42".into());
        r.metadata.tags = vec!["ci".into()];

        assert!(MetadataFilter::default().matches(&r));
        let f = MetadataFilter {
            kinds: vec![MemoryKind::PullRequest],
            repo: Some("github:acme/api".into()),
            task_key: Some("PROJ-42".into()),
            tags_any: vec!["ci".into(), "x".into()],
            ..Default::default()
        };
        assert!(f.matches(&r));
        assert!(
            !MetadataFilter {
                task_key: Some("PROJ-1".into()),
                ..Default::default()
            }
            .matches(&r)
        );
        assert!(
            !MetadataFilter {
                kinds: vec![MemoryKind::Code],
                ..Default::default()
            }
            .matches(&r)
        );
    }
}
