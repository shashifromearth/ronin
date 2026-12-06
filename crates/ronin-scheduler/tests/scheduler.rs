//! The scheduler over the in-memory store: lifecycle, lanes, retries, cancellation, recovery.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use ronin_core::budget::Budget;
use ronin_core::context::RunContext;
use ronin_core::ids::RunId;
use ronin_core::memory::MemoryKind;
use ronin_core::mock::{MockKit, MockLlm, sample_task};
use ronin_core::mode::ModeKind;
use ronin_core::repo::{RepoRef, ScmKind};
use ronin_core::report::{Escalation, EscalationTrigger, StatusCard, TerminatorStatus};
use ronin_core::run::{Run, RunState};
use ronin_core::task::Task;
use ronin_core::traits::llm::{ChatMessage, ChatRequest};
use ronin_core::traits::mode::{AgentMode, ModeOutcome};
use ronin_core::traits::store::{ArtifactFilter, ArtifactStore, AuditLog, RunStore};
use ronin_core::{Result, RoninError};
use ronin_scheduler::{ModeResolver, RunRequest, Scheduler, SchedulerConfig};
use tokio::sync::Semaphore;

fn card(text: &str) -> StatusCard {
    StatusCard {
        ask: "test".into(),
        done: vec![text.into()],
        proof: vec!["test".into()],
        risks: Vec::new(),
        next: "nothing".into(),
    }
}

/// Development-kind test modes (they get the repo's write lane).
enum Behavior {
    /// Waits for a permit, then succeeds.
    Gate(Arc<Semaphore>),
    Escalate,
    /// Fails with a retryable error until the counter reaches `n`.
    FlakyUntil(Arc<AtomicU32>, u32),
    SpendLlm,
    /// Takes idempotent steps until cancelled.
    Spin,
}

struct TestMode(Behavior);

#[async_trait]
impl AgentMode for TestMode {
    fn kind(&self) -> ModeKind {
        ModeKind::Development
    }

    async fn preflight(&self, _ctx: &RunContext) -> Result<()> {
        match &self.0 {
            Behavior::Escalate => Err(RoninError::escalation(
                Escalation::new("ticket is ambiguous", "an answer", "read it", "answer and requeue")
                    .with_trigger(EscalationTrigger::AmbiguousRequirements),
            )),
            _ => Ok(()),
        }
    }

    async fn execute(&self, ctx: &mut RunContext) -> Result<ModeOutcome> {
        match &self.0 {
            Behavior::Gate(gate) => {
                let _permit = gate.acquire().await.expect("open semaphore");
            }
            Behavior::FlakyUntil(calls, n) => {
                if calls.fetch_add(1, Ordering::SeqCst) + 1 < *n {
                    return Err(RoninError::Provider {
                        provider: "llm".into(),
                        message: "503 Service Unavailable".into(),
                        status: Some(503),
                        retryable: true,
                    });
                }
            }
            Behavior::SpendLlm => {
                for _ in 0..3 {
                    ctx.llm(ChatRequest::new(vec![ChatMessage::user("hi")])).await?;
                }
            }
            Behavior::Spin => {
                for i in 0..10_000u32 {
                    ctx.step("spin", &i, || async {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                        Ok(())
                    })
                    .await?;
                }
            }
            Behavior::Escalate => unreachable!("preflight escalates"),
        }
        Ok(ModeOutcome::success(
            card("did the thing"),
            "Lesson one. Lesson two. Lesson three.",
        ))
    }
}

fn resolver(mode: Arc<dyn AgentMode>) -> ModeResolver {
    Arc::new(move |kind| match kind {
        ModeKind::Development => Some(mode.clone()),
        other => ronin_modes::mode_for(other),
    })
}

fn scheduler(kit: &MockKit, mode: Arc<dyn AgentMode>) -> Arc<Scheduler> {
    let config = SchedulerConfig {
        poll_interval_ms: 20,
        retry_backoff_secs: 0,
        ..SchedulerConfig::default()
    };
    Arc::new(Scheduler::new(Arc::new(kit.services()), resolver(mode), config))
}

fn task_in(key: &str, repo: &str) -> Task {
    let mut task = sample_task(key, "Add login rate limit");
    task.repo = Some(RepoRef::new(ScmKind::GitHub, "acme", repo));
    task
}

async fn wait_for(kit: &MockKit, id: RunId, done: impl Fn(RunState) -> bool) -> Run {
    for _ in 0..500 {
        let run = kit.store.get_run(id).await.unwrap();
        if done(run.state) {
            return run;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!(
        "run {id} never reached the expected state: {:?}",
        kit.store.get_run(id).await.unwrap().state
    );
}

#[tokio::test]
async fn runs_a_status_report_end_to_end() {
    let mut kit = MockKit::new();
    kit.llm = Arc::new(MockLlm::with_script([r#"{
        "answer": "PROJ-42 is To Do in the tracker [E1]",
        "supporting": [], "risks": [], "next": "Start it", "reconciliation": "Tracker only"
    }"#]));
    let task = sample_task("PROJ-42", "Add login rate limit");
    kit.tracker.add(task.clone());
    let sched = scheduler(&kit, Arc::new(TestMode(Behavior::Escalate)));

    let mut request = RunRequest::new(ModeKind::StatusReporter);
    request.ask = Some("Where is PROJ-42?".into());
    let run = sched.enqueue(&task, request).await.unwrap();
    assert_eq!(
        (run.state, run.lane.as_str()),
        (RunState::Queued, "github:acme/api#read")
    );

    let report = sched.run_now(run.id).await.unwrap();
    assert_eq!(report.run.state, RunState::Completed, "{:?}", report.run.error);
    let path: Vec<RunState> = report.run.history.iter().map(|h| h.to).collect();
    assert_eq!(
        path,
        vec![
            RunState::Preparing,
            RunState::Planning,
            RunState::Executing,
            RunState::Verifying,
            RunState::Packaging,
            RunState::Reporting,
            RunState::Completed
        ]
    );
    let terminator = report.terminator.unwrap();
    assert_eq!(terminator.status, TerminatorStatus::Success);
    let summary = report.run.summary.unwrap();
    assert!(
        summary.starts_with("Ask:") && summary.lines().next().unwrap().ends_with("Where is PROJ-42?"),
        "{summary}"
    );
    assert!(
        summary.ends_with(&terminator.to_string()),
        "the terminator is the last line"
    );

    let artifacts = kit.store.list_artifacts(&ArtifactFilter::default()).await.unwrap();
    assert!(artifacts.iter().any(|a| a.name == "status-card.md"));
    let lessons: Vec<_> = kit
        .memory
        .records()
        .into_iter()
        .filter(|r| r.kind == MemoryKind::RunSummary)
        .collect();
    assert!(
        lessons
            .iter()
            .any(|r| r.metadata.tags.contains(&"lessons".to_string()) && r.metadata.run_id == Some(run.id))
    );
    assert!(sched.run_now(run.id).await.is_err(), "a finished run is not run again");
}

#[tokio::test]
async fn escalations_block_and_can_be_requeued() {
    let kit = MockKit::new();
    let sched = scheduler(&kit, Arc::new(TestMode(Behavior::Escalate)));
    let run = sched
        .enqueue(&task_in("PROJ-1", "api"), RunRequest::new(ModeKind::Development))
        .await
        .unwrap();
    let report = sched.run_now(run.id).await.unwrap();
    assert_eq!(report.run.state, RunState::Blocked);
    assert_eq!(report.terminator.unwrap().status, TerminatorStatus::Blocked);
    assert!(report.run.error.unwrap().starts_with("BLOCKED · ticket is ambiguous"));
    assert_eq!(report.card.unwrap().next, "answer and requeue");

    let requeued = sched.requeue(run.id, "answered on the ticket").await.unwrap();
    assert_eq!((requeued.state, requeued.attempt), (RunState::Queued, 2));
    assert!(
        sched.requeue(run.id, "again").await.is_err(),
        "only blocked or paused runs requeue"
    );
}

#[tokio::test]
async fn transient_failures_retry_then_succeed() {
    let kit = MockKit::new();
    let calls = Arc::new(AtomicU32::new(0));
    let sched = scheduler(&kit, Arc::new(TestMode(Behavior::FlakyUntil(calls.clone(), 2))));
    let run = sched
        .enqueue(&task_in("PROJ-2", "api"), RunRequest::new(ModeKind::Development))
        .await
        .unwrap();

    let first = sched.run_now(run.id).await.unwrap();
    assert_eq!((first.run.state, first.run.attempt), (RunState::Queued, 2));
    assert!(first.terminator.is_none(), "requeued, not finished");
    let second = sched.run_now(run.id).await.unwrap();
    assert_eq!(second.run.state, RunState::Completed);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn transient_failures_give_up_after_max_attempts() {
    let kit = MockKit::new();
    let sched = scheduler(
        &kit,
        Arc::new(TestMode(Behavior::FlakyUntil(Arc::new(AtomicU32::new(0)), 99))),
    );
    let run = sched
        .enqueue(&task_in("PROJ-3", "api"), RunRequest::new(ModeKind::Development))
        .await
        .unwrap();
    let mut last = sched.run_now(run.id).await.unwrap();
    while last.run.state == RunState::Queued {
        last = sched.run_now(run.id).await.unwrap();
    }
    assert_eq!((last.run.state, last.run.attempt), (RunState::Failed, 3));
    assert!(last.run.error.unwrap().contains("503"));
}

#[tokio::test]
async fn exhausted_budgets_block_with_the_limit() {
    let kit = MockKit::new();
    let sched = scheduler(&kit, Arc::new(TestMode(Behavior::SpendLlm)));
    let mut request = RunRequest::new(ModeKind::Development);
    request.budget = Budget {
        max_llm_calls: Some(2),
        ..Budget::default()
    };
    let run = sched.enqueue(&task_in("PROJ-4", "api"), request).await.unwrap();
    let report = sched.run_now(run.id).await.unwrap();
    assert_eq!(report.run.state, RunState::Blocked);
    let escalation = report.escalation.unwrap();
    assert!(
        matches!(escalation.trigger, Some(EscalationTrigger::BudgetOverrun { .. })),
        "{escalation}"
    );
    assert_eq!(report.run.usage.llm_calls, 2, "usage survives the block");
}

#[tokio::test]
async fn one_run_per_repo_lane_at_a_time() {
    let kit = MockKit::new();
    let gate = Arc::new(Semaphore::new(0));
    let sched = scheduler(&kit, Arc::new(TestMode(Behavior::Gate(gate.clone()))));
    let dev = RunRequest::new(ModeKind::Development);
    let a1 = sched.enqueue(&task_in("PROJ-10", "api"), dev.clone()).await.unwrap();
    let a2 = sched.enqueue(&task_in("PROJ-11", "api"), dev.clone()).await.unwrap();
    let b1 = sched.enqueue(&task_in("PROJ-12", "web"), dev).await.unwrap();

    let started = sched.tick().await.unwrap();
    assert_eq!(started, vec![a1.id, b1.id], "api's second run waits for its lane");
    assert!(sched.tick().await.unwrap().is_empty());
    assert!(sched.run_now(a2.id).await.is_err(), "lane busy");

    gate.add_permits(2);
    wait_for(&kit, a1.id, |s| s == RunState::Completed).await;
    wait_for(&kit, b1.id, |s| s == RunState::Completed).await;
    // The lane is released only after the run is persisted; give the task a moment to finish.
    let mut started = Vec::new();
    for _ in 0..100 {
        started = sched.tick().await.unwrap();
        if !started.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(started, vec![a2.id]);
    gate.add_permits(1);
    wait_for(&kit, a2.id, |s| s == RunState::Completed).await;
}

#[tokio::test]
async fn cancels_queued_and_running_runs() {
    let kit = MockKit::new();
    let sched = scheduler(&kit, Arc::new(TestMode(Behavior::Spin)));
    let queued = sched
        .enqueue(&task_in("PROJ-20", "web"), RunRequest::new(ModeKind::Development))
        .await
        .unwrap();
    let running = sched
        .enqueue(&task_in("PROJ-21", "api"), RunRequest::new(ModeKind::Development))
        .await
        .unwrap();
    assert_eq!(sched.cancel(queued.id).await.unwrap(), RunState::Cancelled);

    assert_eq!(sched.tick().await.unwrap(), vec![running.id]);
    wait_for(&kit, running.id, |s| s == RunState::Executing).await;
    sched.cancel(running.id).await.unwrap();
    let run = wait_for(&kit, running.id, RunState::is_terminal).await;
    assert_eq!(run.state, RunState::Cancelled);
    assert_eq!(kit.store.get_run(queued.id).await.unwrap().state, RunState::Cancelled);
}

#[tokio::test]
async fn another_process_can_cancel_a_running_run() {
    let kit = MockKit::new();
    let worker = scheduler(&kit, Arc::new(TestMode(Behavior::Spin)));
    let cli = scheduler(&kit, Arc::new(TestMode(Behavior::Spin))); // `ronin runs cancel` elsewhere
    let run = worker
        .enqueue(&task_in("PROJ-22", "api"), RunRequest::new(ModeKind::Development))
        .await
        .unwrap();
    assert_eq!(worker.tick().await.unwrap(), vec![run.id]);
    wait_for(&kit, run.id, |s| s == RunState::Executing).await;

    assert_eq!(cli.cancel(run.id).await.unwrap(), RunState::Cancelled);
    // The worker notices at its next step and stops; nothing it writes can undo the cancellation.
    for _ in 0..200 {
        if worker.running().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(worker.running().is_empty(), "the worker stopped");
    assert_eq!(kit.store.get_run(run.id).await.unwrap().state, RunState::Cancelled);
    assert!(cli.cancel(run.id).await.is_err(), "already cancelled");
}

#[tokio::test]
async fn interrupted_runs_resume_after_a_restart() {
    let kit = MockKit::new();
    let task = task_in("PROJ-30", "api");
    let mut run = Run::new(&task, ModeKind::Development, Budget::default());
    for state in [RunState::Preparing, RunState::Planning, RunState::Executing] {
        run.transition(state, None).unwrap();
    }
    ronin_core::traits::store::TaskStore::upsert_task(kit.store.as_ref(), &task)
        .await
        .unwrap();
    kit.store.insert_run(&run).await.unwrap();

    let sched = scheduler(&kit, Arc::new(TestMode(Behavior::Gate(Arc::new(Semaphore::new(1))))));
    assert_eq!(sched.recover_interrupted().await.unwrap(), vec![run.id]);
    let resumed = kit.store.get_run(run.id).await.unwrap();
    assert_eq!((resumed.state, resumed.attempt), (RunState::Queued, 2));
    assert_eq!(sched.run_now(run.id).await.unwrap().run.state, RunState::Completed);
}

#[tokio::test]
async fn shutdown_sends_running_work_back_to_the_queue() {
    let kit = MockKit::new();
    let sched = scheduler(&kit, Arc::new(TestMode(Behavior::Spin)));
    let run = sched
        .enqueue(&task_in("PROJ-40", "api"), RunRequest::new(ModeKind::Development))
        .await
        .unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(sched.clone().serve(async {
        let _ = stopped.await;
    }));
    wait_for(&kit, run.id, |s| s == RunState::Executing).await;
    stop.send(()).unwrap();
    server.await.unwrap().unwrap();
    let after = kit.store.get_run(run.id).await.unwrap();
    assert_eq!(
        after.state,
        RunState::Queued,
        "resumes on the next start, not cancelled"
    );
}

#[tokio::test]
async fn unimplemented_modes_are_refused_at_the_door() {
    // Every mode ships now; an embedder's resolver may still leave some out.
    let kit = MockKit::new();
    let only_development: ModeResolver = {
        let mode: Arc<dyn AgentMode> = Arc::new(TestMode(Behavior::Escalate));
        Arc::new(move |kind| (kind == ModeKind::Development).then(|| mode.clone()))
    };
    let sched = Arc::new(Scheduler::new(
        Arc::new(kit.services()),
        only_development,
        SchedulerConfig::default(),
    ));
    let err = sched
        .enqueue(&task_in("PROJ-50", "api"), RunRequest::new(ModeKind::Triage))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("not implemented"), "{err}");
}

/// A run that opened draft PR #1, as the audit log records it.
async fn opened_pr(kit: &MockKit) -> (Task, Run, String) {
    use ronin_core::audit::{Actor, AuditAction, AuditEntry};
    use ronin_core::traits::scm::PrState;
    use ronin_core::traits::store::TaskStore;

    let mut task = task_in("PROJ-9", "api");
    task.id = kit.store.upsert_task(&task).await.unwrap();
    let mut run = Run::new(&task, ModeKind::Development, Budget::default());
    for state in [
        RunState::Preparing,
        RunState::Planning,
        RunState::Executing,
        RunState::Verifying,
        RunState::Packaging,
        RunState::Reporting,
        RunState::Completed,
    ] {
        run.transition(state, None).unwrap();
    }
    kit.store.insert_run(&run).await.unwrap();
    let repo = task.repo.clone().unwrap();
    let pr = ronin_core::mock::MockScm::pull_request(&repo, 1, "ronin/feat/limit", "Login limit", PrState::Draft);
    kit.scm.add_pull_request(pr.clone());
    let opened = AuditEntry::new(
        Actor::Ronin { run_id: Some(run.id) },
        AuditAction::PrOpened,
        pr.url.clone(),
    )
    .with_run(run.id)
    .with_task(task.id)
    .with_details(
        serde_json::json!({ "number": 1, "state": "draft", "checks": "pending", "review": "review_required" }),
    );
    kit.store.append(opened).await.unwrap();
    (task, run, pr.url)
}

#[tokio::test]
async fn pr_sync_follows_a_draft_until_it_merges() {
    use ronin_core::timeline::{self, Outcome};
    use ronin_core::traits::scm::{ChecksState, PrState, ReviewState};

    let kit = MockKit::new();
    let (task, _run, url) = opened_pr(&kit).await;
    let services = kit.services();

    let report = ronin_scheduler::sync_pull_requests(&services).await.unwrap();
    assert_eq!(
        (report.checked, report.updated.len()),
        (1, 0),
        "still a draft: nothing to record"
    );

    kit.scm.update_pull_request(1, |pr| {
        pr.state = PrState::Open;
        pr.checks = ChecksState::Failing;
    });
    let report = ronin_scheduler::sync_pull_requests(&services).await.unwrap();
    assert_eq!(report.updated, [format!("{url}: open")]);
    let again = ronin_scheduler::sync_pull_requests(&services).await.unwrap();
    assert!(again.updated.is_empty(), "an unchanged PR is not recorded twice");
    let t = timeline::task_timeline(&*kit.store, &task).await.unwrap();
    let pr = t.runs[0].pr.as_ref().unwrap();
    assert_eq!((pr.state.as_str(), pr.checks.as_deref()), ("open", Some("failing")));
    assert_eq!(t.outcome, Outcome::PrOpen);

    let merged_at = ronin_core::time::now();
    kit.scm.update_pull_request(1, |pr| {
        pr.state = PrState::Merged;
        pr.checks = ChecksState::Passing;
        pr.review = ReviewState::Approved;
        pr.merged_at = Some(merged_at);
    });
    let report = ronin_scheduler::sync_pull_requests(&services).await.unwrap();
    assert_eq!(report.updated, [format!("{url}: merged")]);
    let t = timeline::task_timeline(&*kit.store, &task).await.unwrap();
    assert_eq!(t.outcome, Outcome::Merged);
    assert_eq!(t.runs[0].pr.as_ref().unwrap().merged_at, Some(merged_at));
    assert!(t.events.iter().any(|e| e.title == "PR #1 merged"));

    let done = ronin_scheduler::sync_pull_requests(&services).await.unwrap();
    assert_eq!(done.checked, 0, "merged PRs are not asked about again");
    assert_eq!(
        ronin_scheduler::run_for_pull_request(&services, &url)
            .await
            .unwrap()
            .map(|(_, task)| task),
        Some(task.id)
    );
}

#[tokio::test]
async fn serve_syncs_pull_requests_in_the_background() {
    use ronin_core::audit::AuditAction;
    use ronin_core::traits::scm::PrState;

    let kit = MockKit::new();
    let (_task, _run, _url) = opened_pr(&kit).await;
    kit.scm.update_pull_request(1, |pr| pr.state = PrState::Closed);
    let sched = scheduler(&kit, Arc::new(TestMode(Behavior::Escalate)));
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let serving = tokio::spawn(sched.serve(async {
        let _ = stopped.await;
    }));
    let mut recorded = false;
    for _ in 0..100 {
        let log = kit.store.list_audit(0, 1_000).await.unwrap();
        if log.iter().any(|e| e.entry.action == AuditAction::PrUpdated) {
            recorded = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let _ = stop.send(());
    serving.await.unwrap().unwrap();
    assert!(recorded, "the first pass runs when serving starts");
}
