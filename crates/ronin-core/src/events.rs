//! Changes to the store as they happen, for screens that show live state (the API's
//! `/api/events`). [`Watched`] wraps any [`NoSqlStore`]: each write goes through unchanged, then
//! is announced on a broadcast channel. With nobody listening an announcement is one failed send.
//!
//! Only writes made through this process's [`crate::context::Services`] are announced; a
//! `ronin run` in another terminal is not, so a screen still refreshes now and then on its own.

use std::sync::Arc;

use async_trait::async_trait;
use serde::Serialize;
use tokio::sync::broadcast;

use crate::Result;
use crate::artifact::Artifact;
use crate::audit::{AuditAction, AuditEntry, SealedAuditEntry};
use crate::draft::{Draft, DraftStatus};
use crate::ids::{DraftId, RunId, TaskId};
use crate::run::{Checkpoint, IdempotencyKey, Run, RunState, Step};
use crate::task::{Task, TrackerKind};
use crate::traits::store::{
    ArtifactFilter, ArtifactStore, AuditLog, DraftFilter, DraftStore, NoSqlStore, RunFilter, RunStore, TaskFilter,
    TaskStore,
};

/// How many changes a slow listener may fall behind before it is told it missed some.
pub const CAPACITY: usize = 256;

/// One write to the store, as a screen needs to know of it: what changed, not the whole record.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "what", rename_all = "snake_case")]
pub enum Change {
    Task {
        key: String,
    },
    Run {
        id: RunId,
        #[serde(skip_serializing_if = "Option::is_none")]
        task_key: Option<String>,
        state: RunState,
    },
    Draft {
        id: DraftId,
        status: DraftStatus,
    },
    Artifact {
        run_id: RunId,
    },
    Audit {
        seq: u64,
        action: AuditAction,
        #[serde(skip_serializing_if = "Option::is_none")]
        run_id: Option<RunId>,
    },
}

/// A store that announces its writes. Reads pass straight through.
pub struct Watched {
    inner: Arc<dyn NoSqlStore>,
    changes: broadcast::Sender<Change>,
}

impl Watched {
    pub fn new(inner: Arc<dyn NoSqlStore>, changes: broadcast::Sender<Change>) -> Self {
        Self { inner, changes }
    }

    fn announce(&self, change: Change) {
        // Err only means nobody is listening right now.
        let _ = self.changes.send(change);
    }
}

#[async_trait]
impl TaskStore for Watched {
    async fn upsert_task(&self, task: &Task) -> Result<TaskId> {
        let id = self.inner.upsert_task(task).await?;
        self.announce(Change::Task {
            key: task.key().to_string(),
        });
        Ok(id)
    }
    async fn get_task(&self, id: TaskId) -> Result<Task> {
        self.inner.get_task(id).await
    }
    async fn find_task(&self, tracker: TrackerKind, key: &str) -> Result<Option<Task>> {
        self.inner.find_task(tracker, key).await
    }
    async fn list_tasks(&self, filter: &TaskFilter) -> Result<Vec<Task>> {
        self.inner.list_tasks(filter).await
    }
}

#[async_trait]
impl RunStore for Watched {
    async fn insert_run(&self, run: &Run) -> Result<()> {
        self.inner.insert_run(run).await?;
        self.announce(run_change(run));
        Ok(())
    }
    async fn update_run(&self, run: &Run) -> Result<()> {
        self.inner.update_run(run).await?;
        self.announce(run_change(run));
        Ok(())
    }
    async fn get_run(&self, id: RunId) -> Result<Run> {
        self.inner.get_run(id).await
    }
    async fn list_runs(&self, filter: &RunFilter) -> Result<Vec<Run>> {
        self.inner.list_runs(filter).await
    }
    async fn compare_and_set_state(
        &self,
        id: RunId,
        from: RunState,
        to: RunState,
        reason: Option<String>,
    ) -> Result<bool> {
        let moved = self.inner.compare_and_set_state(id, from, to, reason).await?;
        if moved {
            self.announce(Change::Run {
                id,
                task_key: None,
                state: to,
            });
        }
        Ok(moved)
    }
    // Steps and checkpoints are bookkeeping inside a run; the audit entries around them say what
    // a screen shows.
    async fn save_step(&self, step: &Step) -> Result<()> {
        self.inner.save_step(step).await
    }
    async fn get_step(&self, run_id: RunId, key: &IdempotencyKey) -> Result<Option<Step>> {
        self.inner.get_step(run_id, key).await
    }
    async fn list_steps(&self, run_id: RunId) -> Result<Vec<Step>> {
        self.inner.list_steps(run_id).await
    }
    async fn save_checkpoint(&self, checkpoint: &Checkpoint) -> Result<()> {
        self.inner.save_checkpoint(checkpoint).await
    }
    async fn load_checkpoint(&self, run_id: RunId) -> Result<Option<Checkpoint>> {
        self.inner.load_checkpoint(run_id).await
    }
}

fn run_change(run: &Run) -> Change {
    Change::Run {
        id: run.id,
        task_key: Some(run.task_key.clone()),
        state: run.state,
    }
}

#[async_trait]
impl ArtifactStore for Watched {
    async fn put_artifact(&self, artifact: &Artifact) -> Result<()> {
        self.inner.put_artifact(artifact).await?;
        self.announce(Change::Artifact {
            run_id: artifact.run_id,
        });
        Ok(())
    }
    async fn list_artifacts(&self, filter: &ArtifactFilter) -> Result<Vec<Artifact>> {
        self.inner.list_artifacts(filter).await
    }
}

#[async_trait]
impl DraftStore for Watched {
    async fn put_draft(&self, draft: &Draft) -> Result<()> {
        self.inner.put_draft(draft).await?;
        self.announce(Change::Draft {
            id: draft.id,
            status: draft.status,
        });
        Ok(())
    }
    async fn get_draft(&self, id: DraftId) -> Result<Draft> {
        self.inner.get_draft(id).await
    }
    async fn list_drafts(&self, filter: &DraftFilter) -> Result<Vec<Draft>> {
        self.inner.list_drafts(filter).await
    }
}

#[async_trait]
impl AuditLog for Watched {
    async fn append(&self, entry: AuditEntry) -> Result<SealedAuditEntry> {
        let sealed = self.inner.append(entry).await?;
        self.announce(Change::Audit {
            seq: sealed.seq,
            action: sealed.entry.action,
            run_id: sealed.entry.run_id,
        });
        Ok(sealed)
    }
    async fn list_audit(&self, after_seq: u64, limit: usize) -> Result<Vec<SealedAuditEntry>> {
        self.inner.list_audit(after_seq, limit).await
    }
    async fn audit_head(&self) -> Result<Option<SealedAuditEntry>> {
        self.inner.audit_head().await
    }
    // The inner store's own walk (it may page more cleverly than the default).
    async fn verify_audit(&self) -> Result<u64> {
        self.inner.verify_audit().await
    }
}

#[cfg(all(test, feature = "mock"))]
mod tests {
    use super::*;
    use crate::budget::Budget;
    use crate::mock::InMemoryStore;
    use crate::mode::ModeKind;
    use crate::task::ExternalRef;

    #[tokio::test]
    async fn writes_are_announced_and_reads_are_not() {
        let (tx, mut rx) = broadcast::channel(CAPACITY);
        let store = Watched::new(Arc::new(InMemoryStore::default()), tx);
        let task = Task::new(ExternalRef::new(TrackerKind::Jira, "PROJ-1"), "A task");
        let id = store.upsert_task(&task).await.unwrap();
        let mut task = task;
        task.id = id;
        let run = Run::new(&task, ModeKind::Development, Budget::default());
        store.insert_run(&run).await.unwrap();
        assert!(
            store
                .compare_and_set_state(run.id, RunState::Queued, RunState::Preparing, None)
                .await
                .unwrap()
        );
        assert!(
            !store
                .compare_and_set_state(run.id, RunState::Queued, RunState::Preparing, None)
                .await
                .unwrap()
        );
        store.get_run(run.id).await.unwrap();

        assert_eq!(rx.try_recv().unwrap(), Change::Task { key: "PROJ-1".into() });
        assert!(matches!(
            rx.try_recv().unwrap(),
            Change::Run {
                state: RunState::Queued,
                task_key: Some(_),
                ..
            }
        ));
        assert!(matches!(
            rx.try_recv().unwrap(),
            Change::Run {
                state: RunState::Preparing,
                task_key: None,
                ..
            }
        ));
        assert!(rx.try_recv().is_err(), "a refused claim and a read announce nothing");
    }
}
