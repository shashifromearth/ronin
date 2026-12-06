//! One behavioural contract, every backend.
//!
//! The in-memory implementations always run. The live backends run when their environment
//! variable is set, and are skipped (with a note on stderr) otherwise:
//!
//! * `RONIN_TEST_MONGO_URI`, e.g. `mongodb://localhost:27017`. Each test uses a fresh database
//!   and drops it afterwards.
//! * `RONIN_TEST_QDRANT_URL`, e.g. `http://localhost:6334`. Each test uses a fresh collection.
//!
//! `docker compose up mongo qdrant` provides both.

use std::sync::Arc;

use chrono::Duration;
use ronin_core::artifact::{Artifact, ArtifactContent, ArtifactKind};
use ronin_core::audit::{Actor, AuditAction, AuditEntry};
use ronin_core::budget::Budget;
use ronin_core::draft::{ChannelKind, Draft, DraftStatus, DraftTarget};
use ronin_core::memory::{MemoryKind, MemoryRecord, MetadataFilter, RecallQuery};
use ronin_core::mock::{InMemoryStore, MockLlm, sample_task};
use ronin_core::mode::ModeKind;
use ronin_core::policy::Approval;
use ronin_core::run::{Checkpoint, IdempotencyKey, Run, RunState, Step};
use ronin_core::task::{ExternalRef, Task, TrackerKind};
use ronin_core::traits::memory::Memory;
use ronin_core::traits::store::{ArtifactFilter, AuditLog, DraftFilter, NoSqlStore, RunFilter, TaskFilter};
use ronin_core::{RoninError, time};
use ronin_memory::{FileIndex, FileStore, HybridMemory};
use serde_json::json;

// ---------------------------------------------------------------- store contract

async fn tasks_keep_their_id_across_pulls(store: &dyn NoSqlStore) {
    let mut first = sample_task("PROJ-42", "Add login rate limit");
    first.updated_at = time::now() - Duration::hours(2);
    let id = store.upsert_task(&first).await.unwrap();

    // A re-pull builds a fresh `Task` (new id) for the same tracker key.
    let mut again = sample_task("PROJ-42", "Add login rate limit (edited)");
    again.updated_at = time::now() - Duration::hours(1);
    assert_ne!(again.id, id);
    assert_eq!(store.upsert_task(&again).await.unwrap(), id);
    assert_eq!(store.get_task(id).await.unwrap().title, "Add login rate limit (edited)");

    let mut other = Task::new(ExternalRef::new(TrackerKind::GitHub, "acme/api#7"), "Fix flaky test");
    other.updated_at = time::now();
    let other_id = store.upsert_task(&other).await.unwrap();

    let found = store.find_task(TrackerKind::Jira, "PROJ-42").await.unwrap().unwrap();
    assert_eq!(found.id, id);
    assert!(store.find_task(TrackerKind::Linear, "PROJ-42").await.unwrap().is_none());

    let all = store.list_tasks(&TaskFilter::default()).await.unwrap();
    assert_eq!(
        all.iter().map(|t| t.id).collect::<Vec<_>>(),
        vec![other_id, id],
        "most recently updated first"
    );
    let jira = store
        .list_tasks(&TaskFilter {
            tracker: Some(TrackerKind::Jira),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(jira.len(), 1);
    let repo = first.repo.as_ref().unwrap().key();
    let by_repo = store
        .list_tasks(&TaskFilter {
            repo: Some(repo),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(by_repo.iter().map(|t| t.id).collect::<Vec<_>>(), vec![id]);
    assert!(matches!(
        store.get_task(ronin_core::ids::TaskId::new()).await,
        Err(RoninError::NotFound { .. })
    ));
}

async fn runs_steps_and_checkpoints(store: &dyn NoSqlStore) {
    let task = sample_task("PROJ-1", "Docs for export");
    let mut runs = Vec::new();
    for mode in [ModeKind::Development, ModeKind::StatusReporter] {
        let run = Run::new(&task, mode, Budget::default());
        store.insert_run(&run).await.unwrap();
        runs.push(run);
    }

    // Compare-and-set: exactly one of two schedulers claiming the same run wins.
    let id = runs[0].id;
    assert!(
        store
            .compare_and_set_state(id, RunState::Queued, RunState::Preparing, Some("claim".into()))
            .await
            .unwrap()
    );
    assert!(
        !store
            .compare_and_set_state(id, RunState::Queued, RunState::Preparing, None)
            .await
            .unwrap()
    );
    let claimed = store.get_run(id).await.unwrap();
    assert_eq!(claimed.state, RunState::Preparing);
    assert_eq!(claimed.history.last().unwrap().reason.as_deref(), Some("claim"));
    // Illegal transitions are refused, not stored.
    assert!(
        store
            .compare_and_set_state(id, RunState::Preparing, RunState::Completed, None)
            .await
            .is_err()
    );
    assert_eq!(store.get_run(id).await.unwrap().state, RunState::Preparing);

    let queued = store
        .list_runs(&RunFilter {
            states: vec![RunState::Queued],
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(queued.iter().map(|r| r.id).collect::<Vec<_>>(), vec![runs[1].id]);
    let lane = runs[1].lane.clone();
    let in_lane = store
        .list_runs(&RunFilter {
            lane: Some(lane),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(in_lane.len(), 1);
    let all = store
        .list_runs(&RunFilter {
            task_id: Some(task.id),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(
        all.iter().map(|r| r.id).collect::<Vec<_>>(),
        runs.iter().map(|r| r.id).collect::<Vec<_>>()
    );

    let mut stray = Run::new(&task, ModeKind::Docs, Budget::default());
    stray.summary = Some("never inserted".into());
    assert!(matches!(
        store.update_run(&stray).await,
        Err(RoninError::NotFound { .. })
    ));

    // Steps upsert on (run, idempotency key) and list by index.
    let key = |name: &str| IdempotencyKey::derive(id, name, &json!({ "n": name })).unwrap();
    let mut plan = Step::new(id, 0, "plan", key("plan"));
    store.save_step(&Step::new(id, 1, "edit", key("edit"))).await.unwrap();
    store.save_step(&plan).await.unwrap();
    plan.output = json!({ "files": ["src/lib.rs"] });
    store.save_step(&plan).await.unwrap();
    let steps = store.list_steps(id).await.unwrap();
    assert_eq!(
        steps.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
        ["plan", "edit"]
    );
    assert_eq!(
        store.get_step(id, &key("plan")).await.unwrap().unwrap().output,
        plan.output
    );
    assert!(store.get_step(runs[1].id, &key("plan")).await.unwrap().is_none());

    assert!(store.load_checkpoint(id).await.unwrap().is_none());
    let checkpoint = Checkpoint {
        run_id: id,
        state: RunState::Executing,
        next_step: 2,
        usage: Default::default(),
        data: json!({ "branch": "ronin/feat/proj-1" }),
        saved_at: time::now(),
    };
    store.save_checkpoint(&checkpoint).await.unwrap();
    store
        .save_checkpoint(&Checkpoint {
            next_step: 3,
            ..checkpoint.clone()
        })
        .await
        .unwrap();
    assert_eq!(store.load_checkpoint(id).await.unwrap().unwrap().next_step, 3);
}

async fn artifacts_and_drafts(store: &dyn NoSqlStore) {
    let task = sample_task("PROJ-2", "Status");
    let run = Run::new(&task, ModeKind::StatusReporter, Budget::default());
    let text = |body: &str| ArtifactContent::Text { body: body.into() };
    let plan = Artifact::new(run.id, task.id, ArtifactKind::Plan, "plan.md", text("1. read"));
    let patch = Artifact::new(run.id, task.id, ArtifactKind::Patch, "diff", text("+x"));
    let elsewhere = Artifact::new(
        ronin_core::ids::RunId::new(),
        task.id,
        ArtifactKind::Plan,
        "p",
        text("."),
    );
    for a in [&plan, &patch, &elsewhere] {
        store.put_artifact(a).await.unwrap();
    }
    let for_run = store
        .list_artifacts(&ArtifactFilter {
            run_id: Some(run.id),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(for_run, vec![plan.clone(), patch.clone()]);
    let plans = store
        .list_artifacts(&ArtifactFilter {
            task_id: Some(task.id),
            kinds: vec![ArtifactKind::Plan],
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(plans.len(), 2);

    let mut drafts = Vec::new();
    for n in 0..3 {
        let mut d = Draft::new(
            DraftTarget::new(ChannelKind::Slack, "#eng"),
            None,
            format!("update {n}"),
        );
        d.run_id = Some(run.id);
        store.put_draft(&d).await.unwrap();
        drafts.push(d);
    }
    drafts[1]
        .approve(Approval::human("alice", Some("lgtm".into())))
        .unwrap();
    store.put_draft(&drafts[1]).await.unwrap();
    assert_eq!(store.get_draft(drafts[1].id).await.unwrap(), drafts[1]);

    let newest_first = store
        .list_drafts(&DraftFilter {
            run_id: Some(run.id),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(
        newest_first.iter().map(|d| d.id).collect::<Vec<_>>(),
        drafts.iter().rev().map(|d| d.id).collect::<Vec<_>>()
    );
    let pending = store
        .list_drafts(&DraftFilter {
            statuses: vec![DraftStatus::Pending],
            limit: Some(1),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(pending.iter().map(|d| d.id).collect::<Vec<_>>(), vec![drafts[2].id]);
    assert!(matches!(
        store.get_draft(ronin_core::ids::DraftId::new()).await,
        Err(RoninError::NotFound { .. })
    ));
}

/// Concurrent writers must produce one unbroken chain: no duplicate or skipped `seq`.
async fn audit_chain_survives_concurrent_writers(store: Arc<dyn NoSqlStore>) {
    assert!(store.audit_head().await.unwrap().is_none());
    let writers: Vec<_> = (0..12)
        .map(|n| {
            let store = store.clone();
            tokio::spawn(async move {
                let entry = AuditEntry::new(Actor::System, AuditAction::DraftHeld, format!("draft-{n}"))
                    .with_details(json!({ "writer": n, "why": "draft_only" }));
                store.append(entry).await.unwrap()
            })
        })
        .collect();
    let mut seqs = Vec::new();
    for w in writers {
        seqs.push(w.await.unwrap().seq);
    }
    seqs.sort_unstable();
    assert_eq!(seqs, (1..=12).collect::<Vec<u64>>());
    assert_eq!(store.verify_audit().await.unwrap(), 12);
    assert_eq!(
        store
            .list_audit(10, 100)
            .await
            .unwrap()
            .iter()
            .map(|e| e.seq)
            .collect::<Vec<_>>(),
        [11, 12]
    );
    assert_eq!(store.audit_head().await.unwrap().unwrap().seq, 12);
}

/// A fresh, empty directory for one file-backed test.
fn scratch(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir()
        .join("ronin-conformance")
        .join(format!("{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

macro_rules! store_suite {
    ($($name:ident),* $(,)?) => {
        mod in_memory_store {
            use super::*;
            $(#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn $name() {
                let store: Arc<dyn NoSqlStore> = Arc::new(InMemoryStore::new());
                super::run_store_case(stringify!($name), store).await;
            })*
        }
        mod file_store {
            use super::*;
            $(#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn $name() {
                let store: Arc<dyn NoSqlStore> =
                    Arc::new(FileStore::open(super::scratch(stringify!($name)).join("state.json")).unwrap());
                super::run_store_case(stringify!($name), store).await;
            })*
        }
        #[cfg(feature = "mongo")]
        mod mongo_store {
            use super::*;
            $(#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn $name() {
                let Some(db) = live::mongo().await else { return };
                super::run_store_case(stringify!($name), db.store.clone()).await;
                db.drop().await;
            })*
        }
    };
}

/// A run cancelled by one process cannot be written back to life by another that still holds it.
async fn cancellation_is_final(store: &dyn NoSqlStore) {
    let task = sample_task("PROJ-77", "Cancel me");
    let mut run = Run::new(&task, ModeKind::Development, Budget::default());
    store.insert_run(&run).await.unwrap();
    assert!(
        store
            .compare_and_set_state(run.id, RunState::Queued, RunState::Preparing, None)
            .await
            .unwrap()
    );
    run.transition(RunState::Preparing, None).unwrap();
    assert!(
        store
            .compare_and_set_state(run.id, RunState::Preparing, RunState::Cancelled, None)
            .await
            .unwrap()
    );

    // The worker's stale copy moves on and tries to save.
    run.transition(RunState::Planning, None).unwrap();
    assert!(matches!(store.update_run(&run).await, Err(RoninError::Cancelled)));
    assert_eq!(store.get_run(run.id).await.unwrap().state, RunState::Cancelled);
    // Recording the cancellation itself is fine.
    run.transition(RunState::Cancelled, None).unwrap();
    store.update_run(&run).await.unwrap();
}

async fn run_store_case(name: &str, store: Arc<dyn NoSqlStore>) {
    match name {
        "cancel_final" => cancellation_is_final(&*store).await,
        "tasks" => tasks_keep_their_id_across_pulls(&*store).await,
        "runs" => runs_steps_and_checkpoints(&*store).await,
        "artifacts_drafts" => artifacts_and_drafts(&*store).await,
        "audit" => audit_chain_survives_concurrent_writers(store).await,
        other => unreachable!("unknown case {other}"),
    }
}

store_suite!(tasks, runs, artifacts_drafts, audit, cancel_final);

// ---------------------------------------------------------------- memory contract

fn record(kind: MemoryKind, task: &str, text: &str) -> MemoryRecord {
    let mut r = MemoryRecord::new(kind, text);
    r.metadata.task_key = Some(task.into());
    r.metadata.repo = Some("github:acme/api".into());
    r
}

async fn recall_contract(memory: &dyn Memory) {
    let records = vec![
        record(
            MemoryKind::PullRequest,
            "PROJ-42",
            "PR #17 adds a per-IP login rate limit to AuthService; CI green",
        ),
        record(
            MemoryKind::RunSummary,
            "PROJ-42",
            "Run blocked: the change touched auth and needs human approval",
        ),
        record(
            MemoryKind::Code,
            "PROJ-7",
            "pub fn render_invoice_pdf(report: &Report) -> Result<Vec<u8>>",
        ),
        record(
            MemoryKind::Chat,
            "PROJ-9",
            "standup: the PDF export is slow on large reports",
        ),
    ];
    let ids = memory.remember(records.clone()).await.unwrap();
    assert_eq!(ids, records.iter().map(|r| r.id).collect::<Vec<_>>());

    let hits = memory.recall(&RecallQuery::new("login rate limit PR")).await.unwrap();
    assert_eq!(hits[0].record.id, records[0].id, "{hits:#?}");
    assert!(hits[0].lexical_rank.is_some(), "BM25 must contribute");
    assert!(hits.iter().all(|h| h.record.embedding.is_none()));

    // Identifier-shaped query finds snake_case code through the tokenizer.
    let hits = memory
        .recall(&RecallQuery::new("renderInvoicePdf").with_k(1))
        .await
        .unwrap();
    assert_eq!(hits[0].record.id, records[2].id);

    let scoped = RecallQuery::new("pdf export report").with_filter(MetadataFilter {
        task_key: Some("PROJ-42".into()),
        ..Default::default()
    });
    assert!(
        memory
            .recall(&scoped)
            .await
            .unwrap()
            .iter()
            .all(|h| h.record.metadata.task_key.as_deref() == Some("PROJ-42"))
    );

    let kinds = RecallQuery::new("pdf export").with_filter(MetadataFilter {
        kinds: vec![MemoryKind::Chat],
        ..Default::default()
    });
    let hits = memory.recall(&kinds).await.unwrap();
    assert_eq!(
        hits.iter().map(|h| h.record.id).collect::<Vec<_>>(),
        vec![records[3].id]
    );
}

#[tokio::test]
async fn in_memory_recall() {
    recall_contract(&HybridMemory::in_memory(Arc::new(MockLlm::new()))).await;
}

#[tokio::test]
async fn file_index_recall() {
    let path = scratch("file_index_recall").join("memory.json");
    let index = Arc::new(FileIndex::open(&path).await.unwrap());
    recall_contract(&HybridMemory::new(Arc::new(MockLlm::new()), index.clone(), index)).await;

    // A restart (or a second process) sees everything, embeddings included.
    let reopened = Arc::new(FileIndex::open(&path).await.unwrap());
    assert_eq!(reopened.len().await, 4);
    let memory = HybridMemory::new(Arc::new(MockLlm::new()), reopened.clone(), reopened);
    let hits = memory.recall(&RecallQuery::new("login rate limit PR")).await.unwrap();
    assert!(hits[0].record.text.contains("PR #17"), "{hits:#?}");
    assert!(hits[0].dense_rank.is_some(), "embeddings must survive a reload");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn file_store_is_shared_between_handles() {
    let path = scratch("file_store_shared").join("state.json");
    let a: Arc<dyn NoSqlStore> = Arc::new(FileStore::open(&path).unwrap());
    let b: Arc<dyn NoSqlStore> = Arc::new(FileStore::open(&path).unwrap());
    let task = sample_task("PROJ-1", "Shared");
    a.upsert_task(&task).await.unwrap();
    assert_eq!(b.get_task(task.id).await.unwrap().title, "Shared");

    // Interleaved writers through two handles (two processes, in effect) keep one valid chain.
    let mut joins = Vec::new();
    for i in 0..20 {
        let store = if i % 2 == 0 { a.clone() } else { b.clone() };
        joins.push(tokio::spawn(async move {
            store
                .append(AuditEntry::new(Actor::System, AuditAction::DraftHeld, format!("w{i}")))
                .await
                .unwrap()
        }));
    }
    for j in joins {
        j.await.unwrap();
    }
    assert_eq!(a.audit_head().await.unwrap().unwrap().seq, 20);
    let reopened = FileStore::open(&path).unwrap();
    assert_eq!(reopened.list_audit(0, 100).await.unwrap().len(), 20);
    assert!(!path.with_extension("lock").exists(), "locks are released");
}

#[cfg(feature = "qdrant")]
#[tokio::test]
async fn qdrant_recall() {
    let Some(qdrant) = live::qdrant() else { return };
    let memory = HybridMemory::new(Arc::new(MockLlm::new()), qdrant.clone(), qdrant);
    recall_contract(&memory).await;
}

// ---------------------------------------------------------------- live backends

#[cfg(any(feature = "mongo", feature = "qdrant"))]
mod live {
    use std::sync::Arc;

    #[cfg(feature = "mongo")]
    use ronin_core::secret::Secret;
    #[cfg(feature = "mongo")]
    use ronin_core::traits::store::NoSqlStore;
    #[cfg(feature = "mongo")]
    use ronin_memory::{MongoConfig, MongoNoSql};
    #[cfg(feature = "qdrant")]
    use ronin_memory::{QdrantConfig, QdrantMemory};

    fn var(name: &str) -> Option<String> {
        match std::env::var(name) {
            Ok(v) if !v.trim().is_empty() => Some(v),
            _ => {
                eprintln!("skipped: set {name} to run against a live backend");
                None
            }
        }
    }

    fn unique(prefix: &str) -> String {
        format!("{prefix}_{}", uuid::Uuid::now_v7().simple())
    }

    #[cfg(feature = "mongo")]
    pub struct MongoDb {
        pub store: Arc<dyn NoSqlStore>,
        inner: Arc<MongoNoSql>,
    }

    #[cfg(feature = "mongo")]
    impl MongoDb {
        pub async fn drop(self) {
            self.inner.database().drop().await.expect("drop test database");
        }
    }

    #[cfg(feature = "mongo")]
    pub async fn mongo() -> Option<MongoDb> {
        let uri = var("RONIN_TEST_MONGO_URI")?;
        let config = MongoConfig {
            uri: Secret::new(uri),
            database: unique("ronin_test"),
        };
        let inner = Arc::new(
            MongoNoSql::connect(&config)
                .await
                .expect("connect to RONIN_TEST_MONGO_URI"),
        );
        Some(MongoDb {
            store: inner.clone(),
            inner,
        })
    }

    #[cfg(feature = "qdrant")]
    pub fn qdrant() -> Option<Arc<QdrantMemory>> {
        let url = var("RONIN_TEST_QDRANT_URL")?;
        let config = QdrantConfig {
            url,
            collection: unique("ronin_test"),
            ..Default::default()
        };
        Some(Arc::new(
            QdrantMemory::connect(config).expect("connect to RONIN_TEST_QDRANT_URL"),
        ))
    }
}
