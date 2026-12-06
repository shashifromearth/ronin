//! Ronin's scheduler: a durable queue of runs, executed one at a time per repository lane.
//!
//! * **Durable.** Runs live in the `RunStore`; the scheduler keeps only bookkeeping in memory.
//!   A run is claimed with an atomic `Queued → Preparing` compare-and-set, so two schedulers
//!   never start the same run.
//! * **Sequential per repo.** A run's lane is its repository (read-only modes get a separate
//!   `#read` lane), and a lane runs one run at a time: two Development runs never share a
//!   checkout. Different lanes run concurrently, up to `max_concurrent_lanes`.
//! * **Resumable.** Modes do their work in idempotent steps. A run interrupted by a crash, a
//!   shutdown or a transient provider failure goes back to the queue and replays its finished
//!   steps for free.
//! * **The runner owns the lifecycle.** It walks the run through its states, turns errors into
//!   outcomes (an escalation or an exhausted budget blocks; a transient failure retries with
//!   backoff; anything else fails), stores the status card and terminator, and saves the run's
//!   lessons to memory. Modes only see `RunContext`.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use ronin_core::artifact::{ArtifactContent, ArtifactKind};
use ronin_core::audit::{Actor, AuditAction, AuditEntry};
use ronin_core::budget::Budget;
use ronin_core::context::{CancelHandle, RunContext, Services};
use ronin_core::draft::DraftTarget;
use ronin_core::ids::RunId;
use ronin_core::memory::{MemoryKind, MemoryRecord};
use ronin_core::mode::ModeKind;
use ronin_core::policy::Approval;
use ronin_core::report::{Escalation, EscalationTrigger, RunTerminator, StatusCard, TerminatorStatus};
use ronin_core::run::{Run, RunState};
use ronin_core::task::{Task, TrackerKind};
use ronin_core::traits::mode::{AgentMode, ModeOutcome};
use ronin_core::traits::store::RunFilter;
use ronin_core::{Result, RoninError};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tracing::Instrument;

mod pr_sync;
mod triggers;
pub use pr_sync::{PrSyncReport, run_for_pull_request, sync_pull_requests};
pub use triggers::{TriggerConfig, TriggerDecision, TriggerOutcome, TriggerReport, Triggers};

/// The task for `key`: the stored copy, or (when absent or `refresh` is set) a fresh pull from
/// its tracker, stored with its id kept. What `ronin run PROJ-42` and `POST /api/runs` start from.
pub async fn resolve_task(services: &Services, tracker: TrackerKind, key: &str, refresh: bool) -> Result<Task> {
    let key = key.trim();
    if key.is_empty() {
        return Err(RoninError::invalid_input("empty task key"));
    }
    if !refresh && let Some(task) = services.store.find_task(tracker, key).await? {
        return Ok(task);
    }
    let fetched = match services.tracker(tracker) {
        Ok(client) => client.get(key).await,
        Err(e) => Err(e),
    };
    match fetched {
        Ok(mut task) => {
            task.id = services.store.upsert_task(&task).await?;
            Ok(task)
        }
        // Offline or tracker down: a stored copy is still a fine starting point.
        Err(e) if refresh => match services.store.find_task(tracker, key).await? {
            Some(task) => {
                tracing::warn!(task = key, error = %e, "tracker unavailable; using the stored copy");
                Ok(task)
            }
            None => Err(e),
        },
        Err(e) => Err(e),
    }
}

/// Which implementation runs a mode. `ronin_modes::mode_for` in production.
pub type ModeResolver = Arc<dyn Fn(ModeKind) -> Option<Arc<dyn AgentMode>> + Send + Sync>;

/// The happy path, in order. Other states (paused, blocked, terminal) are reached directly.
const PATH: [RunState; 8] = [
    RunState::Queued,
    RunState::Preparing,
    RunState::Planning,
    RunState::Executing,
    RunState::Verifying,
    RunState::Packaging,
    RunState::Reporting,
    RunState::Completed,
];

const ACTIVE: [RunState; 6] = [
    RunState::Preparing,
    RunState::Planning,
    RunState::Executing,
    RunState::Verifying,
    RunState::Packaging,
    RunState::Reporting,
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SchedulerConfig {
    pub max_concurrent_lanes: usize,
    pub poll_interval_ms: u64,
    /// Attempts per run for transient failures (provider outages, open circuits).
    pub max_attempts: u32,
    /// Wait before a transient failure is retried; multiplied by the attempt number.
    pub retry_backoff_secs: u64,
    /// How often `serve` asks the code host about the PRs Ronin opened (ready, checks, review,
    /// merged, closed) and records changes on their timelines. 0 turns it off.
    pub pr_sync_secs: u64,
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            max_concurrent_lanes: 4,
            poll_interval_ms: 1_000,
            max_attempts: 3,
            retry_backoff_secs: 30,
            pr_sync_secs: 300,
        }
    }
}

/// What a human asked for.
#[derive(Debug, Clone)]
pub struct RunRequest {
    pub mode: ModeKind,
    pub budget: Budget,
    pub dry_run: bool,
    pub ask: Option<String>,
    pub reply_to: Option<DraftTarget>,
    /// `--allow-sensitive`: a human's go-ahead for migrations, auth and the like. Held in memory
    /// only: a run resumed by another process asks again.
    pub allow_sensitive: Option<Approval>,
    /// Who asked, when it was not a person at a Ronin prompt (e.g. `mcp:claude-code`); recorded
    /// in the audit log with the queued run.
    pub requested_by: Option<String>,
}

impl RunRequest {
    pub fn new(mode: ModeKind) -> Self {
        Self {
            mode,
            budget: Budget::default(),
            dry_run: false,
            ask: None,
            reply_to: None,
            allow_sensitive: None,
            requested_by: None,
        }
    }
}

/// How a run ended (or why it went back to the queue).
#[derive(Debug, Clone, Serialize)]
pub struct RunReport {
    pub run: Run,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub card: Option<StatusCard>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub escalation: Option<Escalation>,
    /// Absent when the run was requeued rather than finished.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub terminator: Option<RunTerminator>,
}

#[derive(Default)]
struct Inner {
    busy_lanes: HashSet<String>,
    cancels: HashMap<RunId, CancelHandle>,
    not_before: HashMap<RunId, Instant>,
    overrides: HashMap<RunId, Approval>,
    handles: Vec<JoinHandle<()>>,
    shutting_down: bool,
}

pub struct Scheduler {
    services: Arc<Services>,
    modes: ModeResolver,
    config: SchedulerConfig,
    inner: Mutex<Inner>,
    wake: Notify,
    triggers: Option<Arc<Triggers>>,
}

impl Scheduler {
    pub fn new(services: Arc<Services>, modes: ModeResolver, config: SchedulerConfig) -> Self {
        Self {
            services,
            modes,
            config,
            inner: Mutex::new(Inner::default()),
            wake: Notify::new(),
            triggers: None,
        }
    }

    /// Labels and comments on the code host that queue runs; `serve` polls them every
    /// `poll_secs`.
    pub fn with_triggers(mut self, triggers: Triggers) -> Self {
        self.triggers = Some(Arc::new(triggers));
        self
    }

    pub fn triggers(&self) -> Option<&Arc<Triggers>> {
        self.triggers.as_ref()
    }

    pub fn services(&self) -> &Arc<Services> {
        &self.services
    }

    fn inner(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    async fn audit(&self, run: &Run, action: AuditAction, details: serde_json::Value) {
        let entry = AuditEntry::new(Actor::System, action, run.id.to_string())
            .with_run(run.id)
            .with_task(run.task_id)
            .with_details(details);
        if let Err(e) = self.services.store.append(entry).await {
            tracing::warn!(run = %run.id, error = %e, "failed to write audit entry");
        }
    }

    /// Stores the task (keeping its id if seen before) and queues a run for it.
    pub async fn enqueue(&self, task: &Task, request: RunRequest) -> Result<Run> {
        if (self.modes)(request.mode).is_none() {
            return Err(RoninError::invalid_input(format!(
                "mode `{}` is not implemented yet",
                request.mode
            )));
        }
        let mut task = task.clone();
        task.id = self.services.store.upsert_task(&task).await?;
        let mut run = Run::new(&task, request.mode, request.budget).with_dry_run(request.dry_run);
        if let Some(ask) = request.ask {
            run = run.with_ask(ask);
        }
        if let Some(target) = request.reply_to {
            run = run.with_reply_to(target);
        }
        self.services.store.insert_run(&run).await?;
        if let Some(approval) = request.allow_sensitive {
            self.inner().overrides.insert(run.id, approval);
        }
        let mut details = json!({ "mode": run.mode, "lane": run.lane, "dry_run": run.dry_run });
        if let Some(by) = request.requested_by {
            details["requested_by"] = json!(by);
        }
        self.audit(&run, AuditAction::RunQueued, details).await;
        tracing::info!(run = %run.id, task = %run.task_key, mode = %run.mode, lane = %run.lane, "queued");
        self.wake.notify_one();
        Ok(run)
    }

    /// Is another run of `lane` active in the store (another process, or one we lost track of)?
    async fn lane_active_elsewhere(&self, lane: &str) -> Result<bool> {
        let filter = RunFilter {
            states: ACTIVE.to_vec(),
            lane: Some(lane.to_string()),
            ..RunFilter::default()
        };
        Ok(!self.services.store.list_runs(&filter).await?.is_empty())
    }

    /// Claims `run` (Queued → Preparing) if its lane is free. `false`: not claimable now.
    async fn claim(&self, run: &Run) -> Result<bool> {
        {
            let mut inner = self.inner();
            if inner.shutting_down || inner.busy_lanes.contains(&run.lane) {
                return Ok(false);
            }
            if inner.not_before.get(&run.id).is_some_and(|t| *t > Instant::now()) {
                return Ok(false);
            }
            inner.busy_lanes.insert(run.lane.clone());
        }
        let claimed = match self.lane_active_elsewhere(&run.lane).await {
            Ok(false) => {
                self.services
                    .store
                    .compare_and_set_state(run.id, RunState::Queued, RunState::Preparing, Some("claimed".into()))
                    .await
            }
            Ok(true) => Ok(false),
            Err(e) => Err(e),
        };
        if !matches!(claimed, Ok(true)) {
            self.inner().busy_lanes.remove(&run.lane);
        }
        claimed
    }

    /// One scheduling pass: claims the oldest queued run of each free lane, up to capacity, and
    /// starts it in the background. Returns the runs started.
    pub async fn tick(self: &Arc<Self>) -> Result<Vec<RunId>> {
        let queued = self
            .services
            .store
            .list_runs(&RunFilter {
                states: vec![RunState::Queued],
                ..RunFilter::default()
            })
            .await?;
        let mut started = Vec::new();
        for run in queued {
            if self.inner().busy_lanes.len() >= self.config.max_concurrent_lanes.max(1) {
                break;
            }
            if !self.claim(&run).await? {
                continue;
            }
            let this = Arc::clone(self);
            let (id, lane) = (run.id, run.lane.clone());
            let handle = tokio::spawn(async move {
                if let Err(e) = this.drive(id, lane).await {
                    tracing::error!(run = %id, error = %e, "run could not be driven");
                }
            });
            let mut inner = self.inner();
            inner.handles.retain(|h| !h.is_finished());
            inner.handles.push(handle);
            started.push(id);
        }
        Ok(started)
    }

    /// Claims and executes one queued run in the foreground (`ronin run --wait`).
    /// How long until a requeued run may be claimed again, while it is backing off after a
    /// transient failure. `None`: claimable now (or not backing off in this process).
    pub fn backoff_remaining(&self, id: RunId) -> Option<Duration> {
        self.inner()
            .not_before
            .get(&id)
            .and_then(|t| t.checked_duration_since(Instant::now()))
    }

    pub async fn run_now(&self, id: RunId) -> Result<RunReport> {
        let run = self.services.store.get_run(id).await?;
        if run.state != RunState::Queued {
            return Err(RoninError::invalid_input(format!(
                "run {id} is {}, not queued",
                run.state
            )));
        }
        if !self.claim(&run).await? {
            return Err(RoninError::invalid_input(format!(
                "lane `{}` is busy (or the run is backing off); it will run when the lane frees up",
                run.lane
            )));
        }
        self.drive(id, run.lane).await
    }

    /// Executes a claimed run, always releasing its lane.
    /// Each run is one `ronin.run` trace: every model call, command, git and draft step inside it
    /// is a child span, so an OTLP backend shows a run end to end.
    async fn drive(&self, id: RunId, lane: String) -> Result<RunReport> {
        let span = tracing::info_span!(
            "ronin.run",
            run_id = %id,
            lane = %lane,
            task = tracing::field::Empty,
            mode = tracing::field::Empty,
            state = tracing::field::Empty
        );
        let result = self.execute(id).instrument(span.clone()).await;
        if let Ok(report) = &result {
            span.record("state", report.run.state.as_str());
        }
        {
            let mut inner = self.inner();
            inner.busy_lanes.remove(&lane);
            inner.cancels.remove(&id);
        }
        self.wake.notify_one();
        result
    }

    async fn execute(&self, id: RunId) -> Result<RunReport> {
        let run = self.services.store.get_run(id).await?;
        let task = self.services.store.get_task(run.task_id).await?;
        let cancel = CancelHandle::default();
        let approval = {
            let mut inner = self.inner();
            inner.cancels.insert(id, cancel.clone());
            inner.not_before.remove(&id);
            inner.overrides.get(&id).cloned()
        };
        let mut ctx = RunContext::open(run, task, self.services.clone())
            .await?
            .with_cancel_handle(cancel);
        if let Some(approval) = approval {
            ctx = ctx.with_sensitive_override(approval);
        }
        let span = tracing::Span::current();
        span.record("task", ctx.run().task_key.as_str());
        span.record("mode", ctx.mode().as_str());
        tracing::info!(run = %id, task = %ctx.run().task_key, mode = %ctx.mode(), attempt = ctx.run().attempt, "started");

        let Some(mode) = (self.modes)(ctx.mode()) else {
            let error = RoninError::invalid_input(format!("mode `{}` is not implemented", ctx.mode()));
            return self.finish_error(ctx, error).await;
        };
        if let Err(e) = mode.preflight(&ctx).await {
            return self.finish_error(ctx, e).await;
        }
        if let Err(e) = walk(&mut ctx, RunState::Executing).await {
            return self.finish_error(ctx, e).await;
        }
        match mode.execute(&mut ctx).await {
            Ok(outcome) => self.finish_outcome(ctx, outcome).await,
            Err(e) => self.finish_error(ctx, e).await,
        }
    }

    async fn finish_outcome(&self, mut ctx: RunContext, outcome: ModeOutcome) -> Result<RunReport> {
        let card_text = outcome.card.to_string();
        if let Err(e) = ctx
            .emit_artifact(
                ArtifactKind::StatusCard,
                "status-card.md",
                ArtifactContent::Text {
                    body: card_text.clone(),
                },
            )
            .await
        {
            tracing::warn!(run = %ctx.run().id, error = %e, "status card artifact not saved");
        }
        self.remember_lessons(&ctx, &outcome.lessons).await;

        let state = match outcome.status {
            TerminatorStatus::Success => {
                walk(&mut ctx, RunState::Completed).await?;
                RunState::Completed
            }
            TerminatorStatus::Blocked => {
                let reason = outcome.escalation.as_ref().map(ToString::to_string);
                ctx.transition(RunState::Blocked, reason).await?;
                ctx.audit(
                    AuditAction::Escalated,
                    ctx.run().task_key.clone(),
                    json!({ "escalation": outcome.escalation }),
                )
                .await?;
                RunState::Blocked
            }
            TerminatorStatus::Failed => {
                ctx.transition(RunState::Failed, Some("mode reported failure".into()))
                    .await?;
                RunState::Failed
            }
        };
        let terminator = ctx.terminator(outcome.status);
        let mut run = ctx.into_run();
        run.summary = Some(format!("{card_text}\n\n{terminator}"));
        run.error = outcome.escalation.as_ref().map(ToString::to_string);
        self.services.store.update_run(&run).await?;
        tracing::info!(run = %run.id, %state, "{terminator}");
        Ok(RunReport {
            run,
            card: Some(outcome.card),
            escalation: outcome.escalation,
            terminator: Some(terminator),
        })
    }

    /// Lessons are the runner's to keep, whatever the mode's own memory rights.
    async fn remember_lessons(&self, ctx: &RunContext, lessons: &str) {
        let lessons = lessons.trim();
        if lessons.is_empty() || ctx.run().dry_run {
            return;
        }
        let mut record = MemoryRecord::new(MemoryKind::RunSummary, ctx.redact(lessons));
        record.metadata.task_key = Some(ctx.run().task_key.clone());
        record.metadata.task_id = Some(ctx.run().task_id);
        record.metadata.run_id = Some(ctx.run().id);
        record.metadata.repo = ctx.run().repo.as_ref().map(|r| r.key().to_string());
        record.metadata.tags = vec!["lessons".into(), ctx.mode().to_string()];
        if let Err(e) = self.services.memory.remember(vec![record]).await {
            tracing::warn!(run = %ctx.run().id, error = %ctx.redact(&e.to_string()), "lessons not saved to memory");
        }
    }

    async fn finish_error(&self, mut ctx: RunContext, error: RoninError) -> Result<RunReport> {
        let shutting_down = self.inner().shutting_down;
        match error {
            RoninError::Escalation(escalation) => {
                let card = blocked_card(&ctx, &escalation);
                self.finish_outcome(ctx, ModeOutcome::blocked(*escalation, card)).await
            }
            RoninError::BudgetExceeded(exceeded) => {
                let escalation = Escalation::new(
                    format!("budget exceeded: {exceeded}"),
                    "a larger budget for this run",
                    "worked until the limit",
                    "raise the budget and requeue; finished steps replay for free",
                )
                .with_trigger(EscalationTrigger::BudgetOverrun { limit: exceeded.limit });
                let card = blocked_card(&ctx, &escalation);
                self.finish_outcome(ctx, ModeOutcome::blocked(escalation, card)).await
            }
            RoninError::Cancelled if shutting_down => self.requeue_after(ctx, "shutdown", Duration::ZERO).await,
            RoninError::Cancelled => {
                ctx.transition(RunState::Cancelled, Some("cancelled".into())).await?;
                self.finish_terminal(ctx, TerminatorStatus::Failed, None).await
            }
            e if transient(&e).is_some() && ctx.run().attempt < self.config.max_attempts => {
                let wait = transient(&e).unwrap_or_default().max(Duration::from_secs(
                    self.config
                        .retry_backoff_secs
                        .saturating_mul(u64::from(ctx.run().attempt)),
                ));
                let reason = ctx.redact(&e.to_string());
                self.requeue_after(ctx, &reason, wait).await
            }
            e => {
                let message = ctx.redact(&e.to_string());
                tracing::warn!(run = %ctx.run().id, error = %message, "run failed");
                if ctx.run().state.is_terminal() {
                    return Err(e);
                }
                ctx.transition(RunState::Failed, Some(message.clone())).await?;
                self.finish_terminal(ctx, TerminatorStatus::Failed, Some(message)).await
            }
        }
    }

    async fn finish_terminal(
        &self,
        ctx: RunContext,
        status: TerminatorStatus,
        error: Option<String>,
    ) -> Result<RunReport> {
        let terminator = ctx.terminator(status);
        let mut run = ctx.into_run();
        run.error = error;
        run.summary = Some(terminator.to_string());
        self.services.store.update_run(&run).await?;
        tracing::info!(run = %run.id, state = %run.state, "{terminator}");
        Ok(RunReport {
            run,
            card: None,
            escalation: None,
            terminator: Some(terminator),
        })
    }

    /// Paused, then straight back to the queue, not before `wait` has passed.
    async fn requeue_after(&self, mut ctx: RunContext, reason: &str, wait: Duration) -> Result<RunReport> {
        if ctx.run().state.is_active() {
            ctx.transition(RunState::Paused, Some(reason.to_string())).await?;
        }
        ctx.transition(RunState::Queued, Some(format!("retry: {reason}")))
            .await?;
        let run = ctx.into_run();
        self.services.store.update_run(&run).await?;
        self.inner().not_before.insert(run.id, Instant::now() + wait);
        tracing::info!(run = %run.id, attempt = run.attempt, wait_secs = wait.as_secs(), %reason, "requeued");
        Ok(RunReport {
            run,
            card: None,
            escalation: None,
            terminator: None,
        })
    }

    /// Cancels a running run cooperatively, or a waiting one directly.
    pub async fn cancel(&self, id: RunId) -> Result<RunState> {
        if let Some(handle) = self.inner().cancels.get(&id) {
            handle.cancel();
            return Ok(RunState::Cancelled);
        }
        let run = self.services.store.get_run(id).await?;
        // Active in another process: marking it cancelled in the store stops it at its next
        // provider call, and the store refuses to let the owner write over the cancellation.
        if run.state.is_terminal() {
            return Err(RoninError::invalid_input(format!(
                "run {id} is {}; nothing to cancel",
                run.state
            )));
        }
        if self
            .services
            .store
            .compare_and_set_state(id, run.state, RunState::Cancelled, Some("cancelled".into()))
            .await?
        {
            self.audit(
                &run,
                AuditAction::RunTransition,
                json!({ "from": run.state, "to": "cancelled" }),
            )
            .await;
            Ok(RunState::Cancelled)
        } else {
            Err(RoninError::invalid_input(format!("run {id} changed state; try again")))
        }
    }

    /// Puts a blocked or paused run back in the queue (after a human answered or raised the budget).
    pub async fn requeue(&self, id: RunId, reason: &str) -> Result<Run> {
        let run = self.services.store.get_run(id).await?;
        if !matches!(run.state, RunState::Blocked | RunState::Paused) {
            return Err(RoninError::invalid_input(format!(
                "run {id} is {}; only blocked or paused runs requeue",
                run.state
            )));
        }
        if !self
            .services
            .store
            .compare_and_set_state(id, run.state, RunState::Queued, Some(reason.to_string()))
            .await?
        {
            return Err(RoninError::invalid_input(format!("run {id} changed state; try again")));
        }
        self.wake.notify_one();
        self.services.store.get_run(id).await
    }

    /// After a crash: runs left active with no worker go back to the queue to resume. Call once
    /// at startup, and only when this is the only scheduler using the store.
    pub async fn recover_interrupted(&self) -> Result<Vec<RunId>> {
        let filter = RunFilter {
            states: ACTIVE.to_vec(),
            ..RunFilter::default()
        };
        let mut recovered = Vec::new();
        for run in self.services.store.list_runs(&filter).await? {
            if self.inner().cancels.contains_key(&run.id) {
                continue;
            }
            let store = &self.services.store;
            if store
                .compare_and_set_state(run.id, run.state, RunState::Paused, Some("interrupted".into()))
                .await?
                && store
                    .compare_and_set_state(
                        run.id,
                        RunState::Paused,
                        RunState::Queued,
                        Some("resume after restart".into()),
                    )
                    .await?
            {
                tracing::info!(run = %run.id, from = %run.state, "recovered interrupted run");
                recovered.push(run.id);
            }
        }
        Ok(recovered)
    }

    /// Schedules until `shutdown` resolves, then stops claiming, asks running runs to stop at
    /// their next step (they go back to the queue), and waits for them.
    pub async fn serve(self: Arc<Self>, shutdown: impl Future<Output = ()>) -> Result<()> {
        let poll = Duration::from_millis(self.config.poll_interval_ms.max(10));
        let pr_sync = (self.config.pr_sync_secs > 0).then(|| Duration::from_secs(self.config.pr_sync_secs));
        let mut last_sync: Option<Instant> = None;
        let syncing = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let trigger_every = self
            .triggers
            .as_ref()
            .filter(|t| t.config().poll_secs > 0)
            .map(|t| Duration::from_secs(t.config().poll_secs));
        let mut last_poll: Option<Instant> = None;
        let polling = Arc::new(std::sync::atomic::AtomicBool::new(false));
        tokio::pin!(shutdown);
        loop {
            if let Err(e) = self.tick().await {
                tracing::error!(error = %e, "scheduling pass failed");
            }
            // PR follow-up runs beside the queue, never in its way, and never twice at once.
            if let Some(every) = pr_sync
                && last_sync.is_none_or(|at| at.elapsed() >= every)
                && !syncing.swap(true, std::sync::atomic::Ordering::AcqRel)
            {
                last_sync = Some(Instant::now());
                let services = Arc::clone(&self.services);
                let syncing = Arc::clone(&syncing);
                tokio::spawn(async move {
                    match sync_pull_requests(&services).await {
                        Ok(report) if !report.updated.is_empty() || !report.failed.is_empty() => {
                            tracing::info!(
                                checked = report.checked,
                                updated = report.updated.len(),
                                failed = report.failed.len(),
                                "pull requests synced"
                            );
                        }
                        Ok(_) => {}
                        Err(e) => tracing::warn!(error = %e, "pull request sync failed"),
                    }
                    syncing.store(false, std::sync::atomic::Ordering::Release);
                });
            }
            // Triggers too: a slow code host never holds up the queue.
            if let Some(every) = trigger_every
                && last_poll.is_none_or(|at| at.elapsed() >= every)
                && !polling.swap(true, std::sync::atomic::Ordering::AcqRel)
            {
                last_poll = Some(Instant::now());
                let scheduler = Arc::clone(&self);
                let polling = Arc::clone(&polling);
                tokio::spawn(async move {
                    if let Some(triggers) = scheduler.triggers.clone() {
                        match triggers.poll(&scheduler, true).await {
                            Ok(reports) => {
                                for r in reports.iter().filter(|r| !r.failed.is_empty()) {
                                    tracing::warn!(source = %r.source, failed = ?r.failed, "trigger poll incomplete");
                                }
                            }
                            Err(e) => tracing::warn!(error = %e, "trigger poll failed"),
                        }
                    }
                    polling.store(false, std::sync::atomic::Ordering::Release);
                });
            }
            tokio::select! {
                () = &mut shutdown => break,
                () = self.wake.notified() => {}
                () = tokio::time::sleep(poll) => {}
            }
        }
        self.stop_running();
        let handles = std::mem::take(&mut self.inner().handles);
        for handle in handles {
            let _ = handle.await;
        }
        Ok(())
    }

    /// Stops claiming runs and asks every run executing in this process to stop at its next
    /// step; each goes back to the queue, to resume under `ronin serve` or the next `run_now`
    /// caller. Returns the runs asked to stop. For a process that is exiting.
    pub fn stop_running(&self) -> Vec<RunId> {
        let mut inner = self.inner();
        inner.shutting_down = true;
        for handle in inner.cancels.values() {
            handle.cancel();
        }
        inner.cancels.keys().copied().collect()
    }

    /// Runs currently executing in this process.
    pub fn running(&self) -> Vec<RunId> {
        self.inner().cancels.keys().copied().collect()
    }
}

/// Moves the run along the happy path up to `target`. A mode that moved the run off the path
/// (blocked, paused) stops the walk.
async fn walk(ctx: &mut RunContext, target: RunState) -> Result<()> {
    let Some(goal) = PATH.iter().position(|s| *s == target) else {
        return Ok(());
    };
    while let Some(at) = PATH.iter().position(|s| *s == ctx.run().state) {
        if at >= goal {
            break;
        }
        ctx.transition(PATH[at + 1], None).await?;
    }
    Ok(())
}

/// Some(wait) when the error is worth retrying later.
fn transient(error: &RoninError) -> Option<Duration> {
    match error {
        RoninError::CircuitOpen { retry_after_secs, .. } => Some(Duration::from_secs(*retry_after_secs)),
        e if e.is_retryable() => Some(Duration::ZERO),
        _ => None,
    }
}

fn blocked_card(ctx: &RunContext, escalation: &Escalation) -> StatusCard {
    let run = ctx.run();
    StatusCard {
        ask: run
            .ask
            .clone()
            .unwrap_or_else(|| format!("{} {}: {}", run.mode, run.task_key, ctx.task().title)),
        done: Vec::new(),
        proof: vec![format!("run {}", run.id)],
        risks: vec![escalation.to_string()],
        next: escalation.safest_next.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transient_errors_carry_their_wait() {
        let open = RoninError::CircuitOpen {
            name: "llm".into(),
            retry_after_secs: 12,
        };
        assert_eq!(transient(&open), Some(Duration::from_secs(12)));
        let flaky = RoninError::Provider {
            provider: "x".into(),
            message: "502".into(),
            status: Some(502),
            retryable: true,
        };
        assert_eq!(transient(&flaky), Some(Duration::ZERO));
        assert_eq!(transient(&RoninError::invalid_input("no")), None);
    }
}
