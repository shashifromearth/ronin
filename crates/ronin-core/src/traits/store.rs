//! The NoSQL side of memory: tasks, runs, steps, artifacts, drafts and the audit log.
//! MongoDB and SurrealDB implement all of these; [`NoSqlStore`] bundles them.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::artifact::{Artifact, ArtifactKind};
use crate::audit::{AuditEntry, SealedAuditEntry, verify_chain};
use crate::draft::{Draft, DraftStatus};
use crate::ids::{DraftId, RunId, TaskId};
use crate::repo::RepoKey;
use crate::run::{Checkpoint, IdempotencyKey, Run, RunState, Step};
use crate::task::{Task, TaskStatus, TrackerKind};
use crate::{Result, RoninError};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskFilter {
    pub tracker: Option<TrackerKind>,
    pub statuses: Vec<TaskStatus>,
    pub repo: Option<RepoKey>,
    pub limit: Option<usize>,
}

#[async_trait]
pub trait TaskStore: Send + Sync {
    /// Upserts by `(tracker, key)`. A task seen before keeps its original `TaskId`, which is
    /// returned; runs and memory refer to it.
    async fn upsert_task(&self, task: &Task) -> Result<TaskId>;
    async fn get_task(&self, id: TaskId) -> Result<Task>;
    async fn find_task(&self, tracker: TrackerKind, key: &str) -> Result<Option<Task>>;
    /// Most recently updated first.
    async fn list_tasks(&self, filter: &TaskFilter) -> Result<Vec<Task>>;
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RunFilter {
    pub task_id: Option<TaskId>,
    pub states: Vec<RunState>,
    pub lane: Option<String>,
    pub limit: Option<usize>,
}

#[async_trait]
pub trait RunStore: Send + Sync {
    async fn insert_run(&self, run: &Run) -> Result<()>;
    async fn update_run(&self, run: &Run) -> Result<()>;
    async fn get_run(&self, id: RunId) -> Result<Run>;
    /// Oldest first, so the scheduler sees the queue in order.
    async fn list_runs(&self, filter: &RunFilter) -> Result<Vec<Run>>;

    /// Atomically moves a run from `from` to `to` (recording history as `Run::transition` does).
    /// Returns `false` when the run was no longer in `from`: another worker claimed it first.
    /// This is how schedulers claim queued runs without double-starting them.
    async fn compare_and_set_state(
        &self,
        id: RunId,
        from: RunState,
        to: RunState,
        reason: Option<String>,
    ) -> Result<bool>;

    /// Upserts by `(run_id, key)`.
    async fn save_step(&self, step: &Step) -> Result<()>;
    async fn get_step(&self, run_id: RunId, key: &IdempotencyKey) -> Result<Option<Step>>;
    /// Ordered by `index`.
    async fn list_steps(&self, run_id: RunId) -> Result<Vec<Step>>;

    /// One checkpoint per run; saving replaces it.
    async fn save_checkpoint(&self, checkpoint: &Checkpoint) -> Result<()>;
    async fn load_checkpoint(&self, run_id: RunId) -> Result<Option<Checkpoint>>;
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ArtifactFilter {
    pub run_id: Option<RunId>,
    pub task_id: Option<TaskId>,
    pub kinds: Vec<ArtifactKind>,
}

#[async_trait]
pub trait ArtifactStore: Send + Sync {
    async fn put_artifact(&self, artifact: &Artifact) -> Result<()>;
    /// Oldest first.
    async fn list_artifacts(&self, filter: &ArtifactFilter) -> Result<Vec<Artifact>>;
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DraftFilter {
    pub statuses: Vec<DraftStatus>,
    pub run_id: Option<RunId>,
    pub task_id: Option<TaskId>,
    pub limit: Option<usize>,
}

#[async_trait]
pub trait DraftStore: Send + Sync {
    /// Upserts by id.
    async fn put_draft(&self, draft: &Draft) -> Result<()>;
    async fn get_draft(&self, id: DraftId) -> Result<Draft>;
    /// Newest first: the review queue.
    async fn list_drafts(&self, filter: &DraftFilter) -> Result<Vec<Draft>>;
}

/// Append-only. There is deliberately no update or delete.
#[async_trait]
pub trait AuditLog: Send + Sync {
    /// Assigns the next `seq`, links to the current head and seals, atomically.
    async fn append(&self, entry: AuditEntry) -> Result<SealedAuditEntry>;
    /// Entries with `seq > after_seq`, ascending.
    async fn list_audit(&self, after_seq: u64, limit: usize) -> Result<Vec<SealedAuditEntry>>;
    async fn audit_head(&self) -> Result<Option<SealedAuditEntry>>;

    /// Walks the whole chain. Returns the number of entries verified.
    async fn verify_audit(&self) -> Result<u64> {
        const PAGE: usize = 500;
        let mut anchor: Option<(u64, String)> = None;
        loop {
            let after = anchor.as_ref().map_or(0, |(seq, _)| *seq);
            let page = self.list_audit(after, PAGE).await?;
            let Some(last) = page.last() else { break };
            verify_chain(&page, anchor.as_ref().map(|(s, h)| (*s, h.as_str())))?;
            anchor = Some((last.seq, last.hash.clone()));
            if page.len() < PAGE {
                break;
            }
        }
        let verified = anchor.map_or(0, |(seq, _)| seq);
        let head = self.audit_head().await?.map_or(0, |h| h.seq);
        if head != verified {
            return Err(RoninError::AuditChain {
                seq: head,
                reason: format!("head is {head} but the walk ended at {verified}"),
            });
        }
        Ok(verified)
    }
}

pub trait NoSqlStore: TaskStore + RunStore + ArtifactStore + DraftStore + AuditLog {}

impl<T> NoSqlStore for T where T: TaskStore + RunStore + ArtifactStore + DraftStore + AuditLog + ?Sized {}
