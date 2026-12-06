//! MongoDB implementation of every `ronin_core` store trait.
//!
//! Works against a standalone server (no replica set, no transactions): every cross-document
//! invariant is enforced with a unique index plus a conditional write.
//!
//! * Tasks are unique on `(external.tracker, external.key)`, so re-pulls keep the same `TaskId`.
//! * `compare_and_set_state` replaces a run only where `state` still equals `from`.
//! * The audit chain is unique on `seq`. Two writers racing for the same `seq` cannot both insert;
//!   the loser re-reads the head and retries, so the chain never forks.
//!
//! Documents are the entities' own serde form plus `_id` and underscore-prefixed sort keys, which
//! serde ignores on the way back.

use futures_util::TryStreamExt;
use mongodb::bson::{self, Bson, Document, doc};
use mongodb::error::{ErrorKind, WriteFailure};
use mongodb::options::IndexOptions;
use mongodb::{Client, Collection, Database, IndexModel};
use ronin_core::artifact::Artifact;
use ronin_core::audit::{AuditEntry, GENESIS_HASH, SealedAuditEntry};
use ronin_core::draft::Draft;
use ronin_core::ids::{DraftId, RunId, TaskId};
use ronin_core::run::{Checkpoint, IdempotencyKey, Run, RunState, Step};
use ronin_core::secret::{Redactor, Secret};
use ronin_core::task::{Task, TrackerKind};
use ronin_core::traits::store::{
    ArtifactFilter, ArtifactStore, AuditLog, DraftFilter, DraftStore, RunFilter, RunStore, TaskFilter, TaskStore,
};
use ronin_core::{Result, RoninError};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

const TASKS: &str = "tasks";
const RUNS: &str = "runs";
const STEPS: &str = "steps";
const CHECKPOINTS: &str = "checkpoints";
const ARTIFACTS: &str = "artifacts";
const DRAFTS: &str = "drafts";
const AUDIT: &str = "audit";

/// Writers racing for the audit head retry this many times before giving up.
const AUDIT_APPEND_ATTEMPTS: usize = 16;

#[derive(Debug, Clone, Deserialize)]
pub struct MongoConfig {
    /// `mongodb://user:pass@host:27017`. A secret: it usually carries credentials.
    pub uri: Secret,
    #[serde(default = "default_database")]
    pub database: String,
}

fn default_database() -> String {
    "ronin".into()
}

pub struct MongoNoSql {
    db: Database,
    redactor: Redactor,
}

fn ser_err(e: impl std::fmt::Display) -> RoninError {
    RoninError::invalid_input(format!("bson serialization: {e}"))
}

fn de_err(e: impl std::fmt::Display) -> RoninError {
    RoninError::provider(
        "mongodb",
        format!("stored document does not match the current schema: {e}"),
    )
}

fn to_bson<T: Serialize + ?Sized>(value: &T) -> Result<Bson> {
    bson::to_bson(value).map_err(ser_err)
}

/// The entity's serde form, keyed by `id`, plus extra (underscore-prefixed) fields.
fn to_doc<T: Serialize>(id: impl ToString, value: &T, extra: Document) -> Result<Document> {
    let mut d = bson::to_document(value).map_err(ser_err)?;
    d.insert("_id", id.to_string());
    d.extend(extra);
    Ok(d)
}

fn from_doc<T: DeserializeOwned>(mut d: Document) -> Result<T> {
    d.remove("_id");
    bson::from_document(d).map_err(de_err)
}

fn is_duplicate_key(e: &mongodb::error::Error) -> bool {
    match &*e.kind {
        ErrorKind::Write(WriteFailure::WriteError(w)) => w.code == 11000,
        ErrorKind::Command(c) => c.code == 11000,
        _ => false,
    }
}

fn step_doc_id(run_id: RunId, key: &IdempotencyKey) -> String {
    format!("{run_id}:{key}")
}

fn limit(n: Option<usize>) -> i64 {
    n.map_or(0, |n| i64::try_from(n).unwrap_or(i64::MAX))
}

impl MongoNoSql {
    /// Connects and makes sure every index exists (idempotent).
    pub async fn connect(config: &MongoConfig) -> Result<Self> {
        let redactor = Redactor::new().with_secret(&config.uri);
        let client = Client::with_uri_str(config.uri.expose())
            .await
            .map_err(|e| RoninError::Config(format!("mongodb: {}", redactor.scrub(&e.to_string()))))?;
        let store = Self {
            db: client.database(&config.database),
            redactor,
        };
        store.ensure_indexes().await?;
        Ok(store)
    }

    pub fn database(&self) -> &Database {
        &self.db
    }

    fn coll(&self, name: &str) -> Collection<Document> {
        self.db.collection(name)
    }

    fn error(&self, e: mongodb::error::Error) -> RoninError {
        let retryable = matches!(
            &*e.kind,
            ErrorKind::Io(_)
                | ErrorKind::ServerSelection { .. }
                | ErrorKind::ConnectionPoolCleared { .. }
                | ErrorKind::DnsResolve { .. }
        ) || e.contains_label("RetryableWriteError")
            || e.contains_label("TransientTransactionError");
        RoninError::Provider {
            provider: "mongodb".into(),
            message: self.redactor.scrub(&e.to_string()),
            status: None,
            retryable,
        }
    }

    async fn ensure_indexes(&self) -> Result<()> {
        let index = |keys: Document, unique: bool| {
            IndexModel::builder()
                .keys(keys)
                .options(IndexOptions::builder().unique(unique).build())
                .build()
        };
        let plan = [
            (TASKS, index(doc! { "external.tracker": 1, "external.key": 1 }, true)),
            (TASKS, index(doc! { "_updated_ms": -1 }, false)),
            (RUNS, index(doc! { "task_id": 1 }, false)),
            (RUNS, index(doc! { "state": 1, "lane": 1 }, false)),
            (STEPS, index(doc! { "run_id": 1, "index": 1 }, false)),
            (ARTIFACTS, index(doc! { "run_id": 1 }, false)),
            (ARTIFACTS, index(doc! { "task_id": 1 }, false)),
            (DRAFTS, index(doc! { "status": 1 }, false)),
            (DRAFTS, index(doc! { "task_id": 1 }, false)),
            (AUDIT, index(doc! { "seq": 1 }, true)),
        ];
        for (collection, model) in plan {
            self.coll(collection)
                .create_index(model)
                .await
                .map_err(|e| self.error(e))?;
        }
        Ok(())
    }

    async fn find_one<T: DeserializeOwned>(&self, collection: &str, filter: Document) -> Result<Option<T>> {
        self.coll(collection)
            .find_one(filter)
            .await
            .map_err(|e| self.error(e))?
            .map(from_doc)
            .transpose()
    }

    async fn find_many<T: DeserializeOwned>(
        &self,
        collection: &str,
        filter: Document,
        sort: Document,
        limit: i64,
    ) -> Result<Vec<T>> {
        let cursor = self
            .coll(collection)
            .find(filter)
            .sort(sort)
            .limit(limit)
            .await
            .map_err(|e| self.error(e))?;
        let docs: Vec<Document> = cursor.try_collect().await.map_err(|e| self.error(e))?;
        docs.into_iter().map(from_doc).collect()
    }

    async fn upsert(&self, collection: &str, id: String, document: Document) -> Result<()> {
        self.coll(collection)
            .replace_one(doc! { "_id": id }, document)
            .upsert(true)
            .await
            .map_err(|e| self.error(e))?;
        Ok(())
    }
}

#[async_trait::async_trait]
impl TaskStore for MongoNoSql {
    async fn upsert_task(&self, task: &Task) -> Result<TaskId> {
        let natural_key =
            doc! { "external.tracker": to_bson(&task.external.tracker)?, "external.key": &task.external.key };
        // Twice: a concurrent first insert of the same key makes our insert fail; the retry then
        // finds it and updates.
        for _ in 0..2 {
            let existing: Option<Task> = self.find_one(TASKS, natural_key.clone()).await?;
            let mut stored = task.clone();
            if let Some(existing) = &existing {
                stored.id = existing.id;
            }
            let document = to_doc(
                stored.id,
                &stored,
                doc! { "_updated_ms": stored.updated_at.timestamp_millis() },
            )?;
            if existing.is_some() {
                self.upsert(TASKS, stored.id.to_string(), document).await?;
                return Ok(stored.id);
            }
            match self.coll(TASKS).insert_one(document).await {
                Ok(_) => return Ok(stored.id),
                Err(e) if is_duplicate_key(&e) => continue,
                Err(e) => return Err(self.error(e)),
            }
        }
        Err(RoninError::provider(
            "mongodb",
            format!("could not upsert task {}", task.external),
        ))
    }

    async fn get_task(&self, id: TaskId) -> Result<Task> {
        self.find_one(TASKS, doc! { "_id": id.to_string() })
            .await?
            .ok_or_else(|| RoninError::not_found("task", id))
    }

    async fn find_task(&self, tracker: TrackerKind, key: &str) -> Result<Option<Task>> {
        self.find_one(
            TASKS,
            doc! { "external.tracker": to_bson(&tracker)?, "external.key": key },
        )
        .await
    }

    async fn list_tasks(&self, filter: &TaskFilter) -> Result<Vec<Task>> {
        let mut query = Document::new();
        if let Some(tracker) = filter.tracker {
            query.insert("external.tracker", to_bson(&tracker)?);
        }
        if !filter.statuses.is_empty() {
            query.insert("status", doc! { "$in": to_bson(&filter.statuses)? });
        }
        let mut tasks: Vec<Task> = self.find_many(TASKS, query, doc! { "_updated_ms": -1 }, 0).await?;
        // The repo key is derived (lower-cased provider:owner/name), so it is matched here.
        if let Some(repo) = &filter.repo {
            tasks.retain(|t| t.repo.as_ref().map(|r| r.key()).as_ref() == Some(repo));
        }
        tasks.truncate(filter.limit.unwrap_or(usize::MAX));
        Ok(tasks)
    }
}

#[async_trait::async_trait]
impl RunStore for MongoNoSql {
    async fn insert_run(&self, run: &Run) -> Result<()> {
        self.coll(RUNS)
            .insert_one(to_doc(run.id, run, Document::new())?)
            .await
            .map_err(|e| self.error(e))?;
        Ok(())
    }

    async fn update_run(&self, run: &Run) -> Result<()> {
        // Cancellation is final: a process still holding the run cannot write over it.
        let mut filter = doc! { "_id": run.id.to_string() };
        if run.state != RunState::Cancelled {
            filter.insert("state", doc! { "$ne": RunState::Cancelled.as_str() });
        }
        let result = self
            .coll(RUNS)
            .replace_one(filter, to_doc(run.id, run, Document::new())?)
            .await
            .map_err(|e| self.error(e))?;
        if result.matched_count == 0 {
            return match self.get_run(run.id).await {
                Ok(_) => Err(RoninError::Cancelled),
                Err(e) => Err(e),
            };
        }
        Ok(())
    }

    async fn get_run(&self, id: RunId) -> Result<Run> {
        self.find_one(RUNS, doc! { "_id": id.to_string() })
            .await?
            .ok_or_else(|| RoninError::not_found("run", id))
    }

    async fn list_runs(&self, filter: &RunFilter) -> Result<Vec<Run>> {
        let mut query = Document::new();
        if let Some(task_id) = filter.task_id {
            query.insert("task_id", to_bson(&task_id)?);
        }
        if !filter.states.is_empty() {
            query.insert("state", doc! { "$in": to_bson(&filter.states)? });
        }
        if let Some(lane) = &filter.lane {
            query.insert("lane", lane);
        }
        // `_id` is a UUIDv7: ascending is creation order.
        self.find_many(RUNS, query, doc! { "_id": 1 }, limit(filter.limit))
            .await
    }

    async fn compare_and_set_state(
        &self,
        id: RunId,
        from: RunState,
        to: RunState,
        reason: Option<String>,
    ) -> Result<bool> {
        let mut run = self.get_run(id).await?;
        if run.state != from {
            return Ok(false);
        }
        run.transition(to, reason)?;
        let result = self
            .coll(RUNS)
            .replace_one(
                doc! { "_id": id.to_string(), "state": to_bson(&from)? },
                to_doc(id, &run, Document::new())?,
            )
            .await
            .map_err(|e| self.error(e))?;
        Ok(result.matched_count == 1)
    }

    async fn save_step(&self, step: &Step) -> Result<()> {
        let id = step_doc_id(step.run_id, &step.key);
        self.upsert(STEPS, id.clone(), to_doc(id, step, Document::new())?).await
    }

    async fn get_step(&self, run_id: RunId, key: &IdempotencyKey) -> Result<Option<Step>> {
        self.find_one(STEPS, doc! { "_id": step_doc_id(run_id, key) }).await
    }

    async fn list_steps(&self, run_id: RunId) -> Result<Vec<Step>> {
        self.find_many(STEPS, doc! { "run_id": to_bson(&run_id)? }, doc! { "index": 1 }, 0)
            .await
    }

    async fn save_checkpoint(&self, checkpoint: &Checkpoint) -> Result<()> {
        let id = checkpoint.run_id.to_string();
        self.upsert(CHECKPOINTS, id.clone(), to_doc(id, checkpoint, Document::new())?)
            .await
    }

    async fn load_checkpoint(&self, run_id: RunId) -> Result<Option<Checkpoint>> {
        self.find_one(CHECKPOINTS, doc! { "_id": run_id.to_string() }).await
    }
}

#[async_trait::async_trait]
impl ArtifactStore for MongoNoSql {
    async fn put_artifact(&self, artifact: &Artifact) -> Result<()> {
        let id = artifact.id.to_string();
        self.upsert(ARTIFACTS, id.clone(), to_doc(id, artifact, Document::new())?)
            .await
    }

    async fn list_artifacts(&self, filter: &ArtifactFilter) -> Result<Vec<Artifact>> {
        let mut query = Document::new();
        if let Some(run_id) = filter.run_id {
            query.insert("run_id", to_bson(&run_id)?);
        }
        if let Some(task_id) = filter.task_id {
            query.insert("task_id", to_bson(&task_id)?);
        }
        if !filter.kinds.is_empty() {
            query.insert("kind", doc! { "$in": to_bson(&filter.kinds)? });
        }
        self.find_many(ARTIFACTS, query, doc! { "_id": 1 }, 0).await
    }
}

#[async_trait::async_trait]
impl DraftStore for MongoNoSql {
    async fn put_draft(&self, draft: &Draft) -> Result<()> {
        let id = draft.id.to_string();
        self.upsert(DRAFTS, id.clone(), to_doc(id, draft, Document::new())?)
            .await
    }

    async fn get_draft(&self, id: DraftId) -> Result<Draft> {
        self.find_one(DRAFTS, doc! { "_id": id.to_string() })
            .await?
            .ok_or_else(|| RoninError::not_found("draft", id))
    }

    async fn list_drafts(&self, filter: &DraftFilter) -> Result<Vec<Draft>> {
        let mut query = Document::new();
        if !filter.statuses.is_empty() {
            query.insert("status", doc! { "$in": to_bson(&filter.statuses)? });
        }
        if let Some(run_id) = filter.run_id {
            query.insert("run_id", to_bson(&run_id)?);
        }
        if let Some(task_id) = filter.task_id {
            query.insert("task_id", to_bson(&task_id)?);
        }
        self.find_many(DRAFTS, query, doc! { "_id": -1 }, limit(filter.limit))
            .await
    }
}

#[async_trait::async_trait]
impl AuditLog for MongoNoSql {
    async fn append(&self, entry: AuditEntry) -> Result<SealedAuditEntry> {
        for _ in 0..AUDIT_APPEND_ATTEMPTS {
            let head = self.audit_head().await?;
            let (seq, prev) = head.map_or((1, GENESIS_HASH.to_string()), |h| (h.seq + 1, h.hash));
            let sealed = entry.clone().seal(seq, &prev)?;
            match self
                .coll(AUDIT)
                .insert_one(to_doc(sealed.id, &sealed, Document::new())?)
                .await
            {
                Ok(_) => return Ok(sealed),
                Err(e) if is_duplicate_key(&e) => continue,
                Err(e) => return Err(self.error(e)),
            }
        }
        Err(RoninError::provider(
            "mongodb",
            "audit append lost the race too many times",
        ))
    }

    async fn list_audit(&self, after_seq: u64, limit: usize) -> Result<Vec<SealedAuditEntry>> {
        let after = i64::try_from(after_seq).unwrap_or(i64::MAX);
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        self.find_many(AUDIT, doc! { "seq": { "$gt": after } }, doc! { "seq": 1 }, limit)
            .await
    }

    async fn audit_head(&self) -> Result<Option<SealedAuditEntry>> {
        let mut head = self.find_many(AUDIT, Document::new(), doc! { "seq": -1 }, 1).await?;
        Ok(head.pop())
    }
}

#[cfg(test)]
mod tests {
    //! Server-free checks that every entity survives the BSON round trip. Run-time behaviour
    //! against a live server is covered by `tests/live.rs`.

    use super::*;
    use ronin_core::audit::{Actor, AuditAction, verify_chain};
    use ronin_core::budget::Budget;
    use ronin_core::draft::{ChannelKind, DraftTarget};
    use ronin_core::mock::sample_task;
    use ronin_core::mode::ModeKind;
    use ronin_core::policy::Approval;
    use serde_json::json;

    fn round_trip<T: Serialize + DeserializeOwned>(id: impl ToString, value: &T) -> T {
        from_doc(to_doc(id, value, doc! { "_extra": 1 }).unwrap()).unwrap()
    }

    #[test]
    fn entities_survive_bson() {
        let task = sample_task("PROJ-42", "Add login rate limit");
        assert_eq!(round_trip(task.id, &task), task);

        let mut run = Run::new(&task, ModeKind::Development, Budget::default());
        run.transition(RunState::Preparing, Some("go".into())).unwrap();
        assert_eq!(round_trip(run.id, &run), run);

        let mut draft = Draft::new(DraftTarget::new(ChannelKind::Slack, "#eng"), None, "hi");
        draft.approve(Approval::human("alice", None)).unwrap();
        assert_eq!(round_trip(draft.id, &draft), draft);
    }

    #[test]
    fn audit_hashes_survive_bson() {
        let mut chain: Vec<SealedAuditEntry> = Vec::new();
        for seq in 1..=3u64 {
            let prev = chain.last().map_or(GENESIS_HASH.to_string(), |e| e.hash.clone());
            let entry = AuditEntry::new(
                Actor::Ronin {
                    run_id: Some(RunId::new()),
                },
                AuditAction::DraftSent,
                "slack:#eng",
            )
            .with_details(json!({ "n": seq, "ratio": 0.5, "nested": { "b": [1, 2], "a": null } }));
            chain.push(entry.seal(seq, &prev).unwrap());
        }
        let back: Vec<SealedAuditEntry> = chain.iter().map(|e| round_trip(e.id, e)).collect();
        verify_chain(&back, None).unwrap();
    }

    #[test]
    fn ids_are_stored_as_strings() {
        let id = TaskId::new();
        assert!(
            matches!(to_bson(&id).unwrap(), Bson::String(_)),
            "filters compare against strings"
        );
    }
}
