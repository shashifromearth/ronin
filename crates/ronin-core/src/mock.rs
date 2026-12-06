//! In-memory providers for tests, CI and `--dry-run`. Nothing here touches the network or disk.
//! Enable with the `mock` feature.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use crate::artifact::Artifact;
use crate::audit::{AuditEntry, GENESIS_HASH, SealedAuditEntry};
use crate::budget::Usd;
use crate::context::Services;
use crate::draft::{ChannelKind, Draft};
use crate::ids::{DraftId, MemoryId, RunId, TaskId};
use crate::memory::{MemoryRecord, RecallHit, RecallQuery};
use crate::policy::{Approval, ApprovedDraft};
use crate::repo::{RepoRef, ScmKind};
use crate::run::{Checkpoint, IdempotencyKey, Run, RunState, Step};
use crate::task::{ExternalRef, Task, TaskKind, TaskQuery, TrackerKind};
use crate::time::now;
use crate::traits::agent::{AgentOutcome, AgentTask, CodingAgent};
use crate::traits::comm::{CommChannel, SentReceipt};
use crate::traits::llm::{
    ChatRequest, ChatResponse, FinishReason, LlmKind, LlmProvider, ModelPricing, Role, TokenUsage,
};
use crate::traits::memory::Memory;
use crate::traits::scm::{
    ChecksState, CommitId, CommitSpec, DiffStat, FileChurn, PrRequest, PrState, PullRequest, ReviewState, ScmProvider,
    Worktree,
};
use crate::traits::store::{
    ArtifactFilter, ArtifactStore, AuditLog, DraftFilter, DraftStore, RunFilter, RunStore, TaskFilter, TaskStore,
};
use crate::traits::tracker::IssueTracker;
use crate::{Result, RoninError, lock};

/// Lowercased alphanumeric tokens. Shared by the mock embedder and the mock recall.
pub fn tokenize(text: &str) -> impl Iterator<Item = String> + '_ {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(str::to_lowercase)
}

fn fnv1a(s: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in s.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// Deterministic bag-of-words embedding: texts sharing words have positive cosine similarity.
pub fn hashed_embedding(text: &str, dimensions: usize) -> Vec<f32> {
    let dimensions = dimensions.max(1);
    let mut v = vec![0.0f32; dimensions];
    for token in tokenize(text) {
        v[(fnv1a(&token) % dimensions as u64) as usize] += 1.0;
    }
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 0.0 {
        v.iter_mut().for_each(|x| *x /= norm);
    }
    v
}

/// A Jira-shaped task in `github:acme/api` with acceptance criteria.
pub fn sample_task(key: &str, title: &str) -> Task {
    let mut task = Task::new(ExternalRef::new(TrackerKind::Jira, key), title)
        .with_repo(RepoRef::new(ScmKind::GitHub, "acme", "api"))
        .with_description(format!(
            "{title}.\n\n## Acceptance Criteria\n- returns 429 after 5 failed attempts per minute\n- logs the client IP"
        ));
    task.kind = TaskKind::Story;
    task.raw_status = "To Do".into();
    task
}

// ---- store -----------------------------------------------------------------------------------

#[derive(Default)]
struct StoreState {
    tasks: Vec<Task>,
    runs: Vec<Run>,
    steps: Vec<Step>,
    checkpoints: HashMap<RunId, Checkpoint>,
    artifacts: Vec<Artifact>,
    drafts: Vec<Draft>,
    audit: Vec<SealedAuditEntry>,
}

#[derive(Default)]
pub struct InMemoryStore {
    state: Mutex<StoreState>,
}

impl InMemoryStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn audit_entries(&self) -> Vec<SealedAuditEntry> {
        lock(&self.state).audit.clone()
    }
}

fn take<T>(items: impl Iterator<Item = T>, limit: Option<usize>) -> Vec<T> {
    items.take(limit.unwrap_or(usize::MAX)).collect()
}

#[async_trait]
impl TaskStore for InMemoryStore {
    async fn upsert_task(&self, task: &Task) -> Result<TaskId> {
        let mut s = lock(&self.state);
        let existing = s
            .tasks
            .iter_mut()
            .find(|t| t.external.tracker == task.external.tracker && t.external.key == task.external.key);
        match existing {
            Some(t) => {
                let id = t.id;
                *t = Task { id, ..task.clone() };
                Ok(id)
            }
            None => {
                s.tasks.push(task.clone());
                Ok(task.id)
            }
        }
    }

    async fn get_task(&self, id: TaskId) -> Result<Task> {
        lock(&self.state)
            .tasks
            .iter()
            .find(|t| t.id == id)
            .cloned()
            .ok_or_else(|| RoninError::not_found("task", id))
    }

    async fn find_task(&self, tracker: TrackerKind, key: &str) -> Result<Option<Task>> {
        Ok(lock(&self.state)
            .tasks
            .iter()
            .find(|t| t.external.tracker == tracker && t.external.key == key)
            .cloned())
    }

    async fn list_tasks(&self, filter: &TaskFilter) -> Result<Vec<Task>> {
        let s = lock(&self.state);
        let mut tasks: Vec<Task> = s
            .tasks
            .iter()
            .filter(|t| filter.tracker.is_none_or(|k| t.external.tracker == k))
            .filter(|t| filter.statuses.is_empty() || filter.statuses.contains(&t.status))
            .filter(|t| {
                filter
                    .repo
                    .as_ref()
                    .is_none_or(|r| t.repo.as_ref().map(RepoRef::key).as_ref() == Some(r))
            })
            .cloned()
            .collect();
        tasks.sort_by_key(|t| std::cmp::Reverse(t.updated_at));
        Ok(take(tasks.into_iter(), filter.limit))
    }
}

#[async_trait]
impl RunStore for InMemoryStore {
    async fn insert_run(&self, run: &Run) -> Result<()> {
        let mut s = lock(&self.state);
        if s.runs.iter().any(|r| r.id == run.id) {
            return Err(RoninError::invalid_input(format!("run {} already exists", run.id)));
        }
        s.runs.push(run.clone());
        Ok(())
    }

    async fn update_run(&self, run: &Run) -> Result<()> {
        let mut s = lock(&self.state);
        let slot = s
            .runs
            .iter_mut()
            .find(|r| r.id == run.id)
            .ok_or_else(|| RoninError::not_found("run", run.id))?;
        // Cancellation is final: a process still holding the run cannot write over it.
        if slot.state == RunState::Cancelled && run.state != RunState::Cancelled {
            return Err(RoninError::Cancelled);
        }
        *slot = run.clone();
        Ok(())
    }

    async fn get_run(&self, id: RunId) -> Result<Run> {
        lock(&self.state)
            .runs
            .iter()
            .find(|r| r.id == id)
            .cloned()
            .ok_or_else(|| RoninError::not_found("run", id))
    }

    async fn list_runs(&self, filter: &RunFilter) -> Result<Vec<Run>> {
        let s = lock(&self.state);
        let runs = s
            .runs
            .iter()
            .filter(|r| filter.task_id.is_none_or(|id| r.task_id == id))
            .filter(|r| filter.states.is_empty() || filter.states.contains(&r.state))
            .filter(|r| filter.lane.as_ref().is_none_or(|l| &r.lane == l))
            .cloned();
        Ok(take(runs, filter.limit))
    }

    async fn compare_and_set_state(
        &self,
        id: RunId,
        from: RunState,
        to: RunState,
        reason: Option<String>,
    ) -> Result<bool> {
        let mut s = lock(&self.state);
        let run = s
            .runs
            .iter_mut()
            .find(|r| r.id == id)
            .ok_or_else(|| RoninError::not_found("run", id))?;
        if run.state != from {
            return Ok(false);
        }
        run.transition(to, reason)?;
        Ok(true)
    }

    async fn save_step(&self, step: &Step) -> Result<()> {
        let mut s = lock(&self.state);
        match s
            .steps
            .iter_mut()
            .find(|x| x.run_id == step.run_id && x.key == step.key)
        {
            Some(slot) => *slot = step.clone(),
            None => s.steps.push(step.clone()),
        }
        Ok(())
    }

    async fn get_step(&self, run_id: RunId, key: &IdempotencyKey) -> Result<Option<Step>> {
        Ok(lock(&self.state)
            .steps
            .iter()
            .find(|x| x.run_id == run_id && &x.key == key)
            .cloned())
    }

    async fn list_steps(&self, run_id: RunId) -> Result<Vec<Step>> {
        let mut steps: Vec<Step> = lock(&self.state)
            .steps
            .iter()
            .filter(|x| x.run_id == run_id)
            .cloned()
            .collect();
        steps.sort_by_key(|x| x.index);
        Ok(steps)
    }

    async fn save_checkpoint(&self, checkpoint: &Checkpoint) -> Result<()> {
        lock(&self.state)
            .checkpoints
            .insert(checkpoint.run_id, checkpoint.clone());
        Ok(())
    }

    async fn load_checkpoint(&self, run_id: RunId) -> Result<Option<Checkpoint>> {
        Ok(lock(&self.state).checkpoints.get(&run_id).cloned())
    }
}

#[async_trait]
impl ArtifactStore for InMemoryStore {
    async fn put_artifact(&self, artifact: &Artifact) -> Result<()> {
        lock(&self.state).artifacts.push(artifact.clone());
        Ok(())
    }

    async fn list_artifacts(&self, filter: &ArtifactFilter) -> Result<Vec<Artifact>> {
        Ok(lock(&self.state)
            .artifacts
            .iter()
            .filter(|a| filter.run_id.is_none_or(|id| a.run_id == id))
            .filter(|a| filter.task_id.is_none_or(|id| a.task_id == id))
            .filter(|a| filter.kinds.is_empty() || filter.kinds.contains(&a.kind))
            .cloned()
            .collect())
    }
}

#[async_trait]
impl DraftStore for InMemoryStore {
    async fn put_draft(&self, draft: &Draft) -> Result<()> {
        let mut s = lock(&self.state);
        match s.drafts.iter_mut().find(|d| d.id == draft.id) {
            Some(slot) => *slot = draft.clone(),
            None => s.drafts.push(draft.clone()),
        }
        Ok(())
    }

    async fn get_draft(&self, id: DraftId) -> Result<Draft> {
        lock(&self.state)
            .drafts
            .iter()
            .find(|d| d.id == id)
            .cloned()
            .ok_or_else(|| RoninError::not_found("draft", id))
    }

    async fn list_drafts(&self, filter: &DraftFilter) -> Result<Vec<Draft>> {
        let s = lock(&self.state);
        let drafts = s
            .drafts
            .iter()
            .rev()
            .filter(|d| filter.statuses.is_empty() || filter.statuses.contains(&d.status))
            .filter(|d| filter.run_id.is_none_or(|id| d.run_id == Some(id)))
            .filter(|d| filter.task_id.is_none_or(|id| d.task_id == Some(id)))
            .cloned();
        Ok(take(drafts, filter.limit))
    }
}

#[async_trait]
impl AuditLog for InMemoryStore {
    async fn append(&self, entry: AuditEntry) -> Result<SealedAuditEntry> {
        let mut s = lock(&self.state);
        let seq = s.audit.len() as u64 + 1;
        let prev = s.audit.last().map_or(GENESIS_HASH, |e| e.hash.as_str()).to_string();
        let sealed = entry.seal(seq, &prev)?;
        s.audit.push(sealed.clone());
        Ok(sealed)
    }

    async fn list_audit(&self, after_seq: u64, limit: usize) -> Result<Vec<SealedAuditEntry>> {
        Ok(lock(&self.state)
            .audit
            .iter()
            .filter(|e| e.seq > after_seq)
            .take(limit)
            .cloned()
            .collect())
    }

    async fn audit_head(&self) -> Result<Option<SealedAuditEntry>> {
        Ok(lock(&self.state).audit.last().cloned())
    }
}

// ---- LLM -------------------------------------------------------------------------------------

/// Replies from a script (first in, first out), then echoes. Prices at $1/$2 per million tokens.
pub struct MockLlm {
    script: Mutex<VecDeque<String>>,
    requests: Mutex<Vec<ChatRequest>>,
    pricing: ModelPricing,
    dimensions: usize,
}

impl Default for MockLlm {
    fn default() -> Self {
        Self {
            script: Mutex::new(VecDeque::new()),
            requests: Mutex::new(Vec::new()),
            pricing: ModelPricing::new(Usd::from_dollars(1.0), Usd::from_dollars(2.0)),
            dimensions: 64,
        }
    }
}

impl MockLlm {
    pub const MODEL: &'static str = "mock-1";

    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_script<I, S>(responses: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let llm = Self::default();
        lock(&llm.script).extend(responses.into_iter().map(Into::into));
        llm
    }

    pub fn push_response(&self, response: impl Into<String>) {
        lock(&self.script).push_back(response.into());
    }

    /// Every request received, after `RunContext` redaction.
    pub fn requests(&self) -> Vec<ChatRequest> {
        lock(&self.requests).clone()
    }
}

fn approx_tokens(text: &str) -> u64 {
    (text.len() as u64).div_ceil(4).max(1)
}

#[async_trait]
impl LlmProvider for MockLlm {
    fn kind(&self) -> LlmKind {
        LlmKind::Mock
    }

    fn default_model(&self) -> &str {
        Self::MODEL
    }

    async fn complete(&self, request: ChatRequest) -> Result<ChatResponse> {
        let prompt: u64 = request.messages.iter().map(|m| approx_tokens(&m.content)).sum();
        let content = lock(&self.script).pop_front().unwrap_or_else(|| {
            let last = request
                .messages
                .iter()
                .rev()
                .find(|m| m.role == Role::User)
                .map_or("", |m| m.content.as_str());
            format!("mock reply to: {}", last.chars().take(80).collect::<String>())
        });
        let usage = TokenUsage {
            prompt_tokens: prompt,
            completion_tokens: approx_tokens(&content),
        };
        let model = request.model.clone().unwrap_or_else(|| Self::MODEL.to_string());
        lock(&self.requests).push(request);
        Ok(ChatResponse {
            model,
            content,
            tool_calls: Vec::new(),
            usage,
            finish_reason: FinishReason::Stop,
            cost: self.pricing.cost(&usage),
        })
    }

    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        Ok(texts.iter().map(|t| hashed_embedding(t, self.dimensions)).collect())
    }

    fn embedding_dimensions(&self) -> usize {
        self.dimensions
    }
}

// ---- memory ----------------------------------------------------------------------------------

/// Keyword-overlap recall. Good enough to exercise modes; the real hybrid lives in ronin-memory.
#[derive(Default)]
pub struct MockMemory {
    records: Mutex<Vec<MemoryRecord>>,
}

impl MockMemory {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn records(&self) -> Vec<MemoryRecord> {
        lock(&self.records).clone()
    }
}

#[async_trait]
impl Memory for MockMemory {
    async fn remember(&self, records: Vec<MemoryRecord>) -> Result<Vec<MemoryId>> {
        let ids = records.iter().map(|r| r.id).collect();
        lock(&self.records).extend(records);
        Ok(ids)
    }

    async fn recall(&self, query: &RecallQuery) -> Result<Vec<RecallHit>> {
        let wanted: Vec<String> = tokenize(&query.text).collect();
        let records = lock(&self.records);
        let mut scored: Vec<(f64, &MemoryRecord)> = records
            .iter()
            .filter(|r| query.filter.matches(r))
            .map(|r| {
                let have: Vec<String> = tokenize(&r.text).collect();
                (wanted.iter().filter(|w| have.contains(w)).count() as f64, r)
            })
            .filter(|(score, _)| *score > 0.0)
            .collect();
        scored.sort_by(|a, b| b.0.total_cmp(&a.0));
        Ok(scored
            .into_iter()
            .take(query.k)
            .enumerate()
            .map(|(i, (score, record))| RecallHit {
                record: record.clone(),
                score,
                lexical_rank: Some(i as u32 + 1),
                dense_rank: None,
            })
            .collect())
    }
}

// ---- tracker ---------------------------------------------------------------------------------

pub struct MockTracker {
    kind: TrackerKind,
    tasks: Mutex<Vec<Task>>,
}

impl MockTracker {
    pub fn new(kind: TrackerKind, tasks: Vec<Task>) -> Self {
        Self {
            kind,
            tasks: Mutex::new(tasks),
        }
    }

    pub fn add(&self, task: Task) {
        lock(&self.tasks).push(task);
    }
}

#[async_trait]
impl IssueTracker for MockTracker {
    fn kind(&self) -> TrackerKind {
        self.kind
    }

    async fn pull(&self, query: &TaskQuery) -> Result<Vec<Task>> {
        Ok(lock(&self.tasks)
            .iter()
            .filter(|t| {
                query
                    .project
                    .as_ref()
                    .is_none_or(|p| t.key().starts_with(&format!("{p}-")))
            })
            .filter(|t| query.statuses.is_empty() || query.statuses.contains(&t.status))
            .filter(|t| query.labels.is_empty() || query.labels.iter().any(|l| t.labels.contains(l)))
            .filter(|t| query.assignee.is_none() || query.assignee == t.assignee)
            .filter(|t| query.updated_since.is_none_or(|since| t.updated_at >= since))
            .take(query.limit)
            .cloned()
            .collect())
    }

    async fn get(&self, key: &str) -> Result<Task> {
        lock(&self.tasks)
            .iter()
            .find(|t| t.key() == key)
            .cloned()
            .ok_or_else(|| RoninError::not_found("task", key))
    }
}

// ---- SCM -------------------------------------------------------------------------------------

#[derive(Default)]
struct ScmState {
    prs: Vec<PullRequest>,
    pr_diffs: HashMap<u64, String>,
    compare: Option<String>,
    churn: Vec<FileChurn>,
    diff: DiffStat,
    /// Diffs for the next `diff` calls, in order; each becomes the standing diff once seen.
    next_diffs: VecDeque<DiffStat>,
    commits: Vec<String>,
    commit_paths: Vec<Vec<String>>,
    pushes: Vec<String>,
}

/// Records commits and PRs in memory. `set_diff` controls what the next diff/commit sees.
pub struct MockScm {
    kind: ScmKind,
    root: PathBuf,
    state: Mutex<ScmState>,
}

impl MockScm {
    pub fn new(kind: ScmKind) -> Self {
        Self {
            kind,
            root: std::env::temp_dir().join("ronin-mock"),
            state: Mutex::new(ScmState::default()),
        }
    }

    /// Worktrees go under `root` (default: a shared directory in the system temp dir).
    #[must_use]
    pub fn with_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.root = root.into();
        self
    }

    pub fn set_diff(&self, diff: DiffStat) {
        lock(&self.state).diff = diff;
    }

    /// What the next `diff` call returns, after any queued before it. Each queued diff stays the
    /// standing one once seen, so the last also reaches the commit.
    pub fn queue_diff(&self, diff: DiffStat) {
        lock(&self.state).next_diffs.push_back(diff);
    }

    /// Full commit messages, oldest first.
    pub fn commits(&self) -> Vec<String> {
        lock(&self.state).commits.clone()
    }

    /// The paths each commit staged (empty: everything).
    pub fn commit_paths(&self) -> Vec<Vec<String>> {
        lock(&self.state).commit_paths.clone()
    }

    pub fn pushes(&self) -> Vec<String> {
        lock(&self.state).pushes.clone()
    }

    pub fn pull_requests(&self) -> Vec<PullRequest> {
        lock(&self.state).prs.clone()
    }

    pub fn add_pull_request(&self, pr: PullRequest) {
        lock(&self.state).prs.push(pr);
    }

    /// Changes PR `number` as the host would: a human marks it ready, CI finishes, it merges.
    pub fn update_pull_request(&self, number: u64, change: impl FnOnce(&mut PullRequest)) {
        let mut s = lock(&self.state);
        let pr = s
            .prs
            .iter_mut()
            .find(|p| p.number == number)
            .expect("a pull request with that number");
        change(pr);
        pr.updated_at = now();
    }

    /// The unified diff `pull_request_diff` returns for PR `number`.
    pub fn set_pull_request_diff(&self, number: u64, diff: impl Into<String>) {
        lock(&self.state).pr_diffs.insert(number, diff.into());
    }

    /// What `file_churn` reports (empty by default).
    pub fn set_churn(&self, churn: Vec<FileChurn>) {
        lock(&self.state).churn = churn;
    }

    /// The diff every `compare` returns; unset, `compare` finds no branch.
    pub fn set_compare(&self, diff: impl Into<String>) {
        lock(&self.state).compare = Some(diff.into());
    }

    /// A PR as a host would report it, for seeding StatusReporter scenarios.
    pub fn pull_request(repo: &RepoRef, number: u64, head: &str, title: &str, state: PrState) -> PullRequest {
        let at = now();
        PullRequest {
            repo: repo.clone(),
            number,
            url: format!("https://example.invalid/{}/pull/{number}", repo.slug()),
            title: title.to_string(),
            body: String::new(),
            head: head.to_string(),
            base: repo.default_branch.clone(),
            state,
            checks: ChecksState::Pending,
            review: ReviewState::ReviewRequired,
            author: Some("ronin".into()),
            created_at: at,
            updated_at: at,
            merged_at: None,
        }
    }
}

#[async_trait]
impl ScmProvider for MockScm {
    fn kind(&self) -> ScmKind {
        self.kind
    }

    async fn prepare_worktree(&self, repo: &RepoRef, task_key: &str, branch: &str) -> Result<Worktree> {
        Ok(Worktree {
            repo: repo.clone(),
            path: self.root.join(&repo.name).join(task_key),
            branch: branch.to_string(),
            base: repo.default_branch.clone(),
            task_key: task_key.to_string(),
        })
    }

    async fn diff(&self, _worktree: &Worktree) -> Result<DiffStat> {
        let mut s = lock(&self.state);
        if let Some(next) = s.next_diffs.pop_front() {
            s.diff = next;
        }
        Ok(s.diff.clone())
    }

    async fn commit(&self, _worktree: &Worktree, spec: &CommitSpec) -> Result<CommitId> {
        let mut s = lock(&self.state);
        s.commits.push(spec.message.to_string());
        s.commit_paths
            .push(spec.paths.iter().map(|p| p.to_string_lossy().into_owned()).collect());
        Ok(CommitId(format!("{:040x}", s.commits.len())))
    }

    async fn push(&self, worktree: &Worktree) -> Result<()> {
        lock(&self.state).pushes.push(worktree.branch.clone());
        Ok(())
    }

    async fn open_pull_request(&self, request: &PrRequest) -> Result<PullRequest> {
        let mut s = lock(&self.state);
        if let Some(existing) = s
            .prs
            .iter()
            .find(|p| p.repo.key() == request.repo.key() && p.head == request.head)
        {
            return Ok(existing.clone());
        }
        let mut pr = Self::pull_request(
            &request.repo,
            s.prs.len() as u64 + 1,
            &request.head,
            &request.title,
            PrState::Draft,
        );
        pr.body.clone_from(&request.body);
        pr.base.clone_from(&request.base);
        s.prs.push(pr.clone());
        Ok(pr)
    }

    async fn get_pull_request(&self, repo: &RepoRef, number: u64) -> Result<PullRequest> {
        lock(&self.state)
            .prs
            .iter()
            .find(|p| p.repo.key() == repo.key() && p.number == number)
            .cloned()
            .ok_or_else(|| RoninError::not_found("pull request", format!("{}#{number}", repo.slug())))
    }

    async fn find_pull_requests(&self, repo: &RepoRef, query: &str) -> Result<Vec<PullRequest>> {
        let q = query.to_lowercase();
        let mut found: Vec<PullRequest> = lock(&self.state)
            .prs
            .iter()
            .filter(|p| p.repo.key() == repo.key())
            .filter(|p| {
                [&p.title, &p.head, &p.body]
                    .iter()
                    .any(|f| f.to_lowercase().contains(&q))
            })
            .cloned()
            .collect();
        found.sort_by_key(|p| std::cmp::Reverse(p.number));
        Ok(found)
    }

    async fn mark_ready(&self, pr: &PullRequest, _approval: &Approval) -> Result<PullRequest> {
        let mut s = lock(&self.state);
        let slot = s
            .prs
            .iter_mut()
            .find(|p| p.repo.key() == pr.repo.key() && p.number == pr.number)
            .ok_or_else(|| RoninError::not_found("pull request", pr.number))?;
        slot.state = PrState::Open;
        Ok(slot.clone())
    }

    async fn remove_worktree(&self, _worktree: &Worktree) -> Result<()> {
        Ok(())
    }

    async fn pull_request_diff(&self, repo: &RepoRef, number: u64) -> Result<String> {
        lock(&self.state)
            .pr_diffs
            .get(&number)
            .cloned()
            .ok_or_else(|| RoninError::not_found("pull request", format!("{}#{number}", repo.slug())))
    }

    async fn file_churn(&self, _worktree: &Worktree, _days: u32, limit: usize) -> Result<Vec<FileChurn>> {
        Ok(lock(&self.state).churn.iter().take(limit).cloned().collect())
    }

    async fn compare(&self, repo: &RepoRef, _base: &str, head: &str) -> Result<String> {
        lock(&self.state)
            .compare
            .clone()
            .ok_or_else(|| RoninError::not_found("branch", format!("{}@{head}", repo.slug())))
    }
}

// ---- comm ------------------------------------------------------------------------------------

/// Records what it was asked to send.
pub struct MockComm {
    kind: ChannelKind,
    sent: Mutex<Vec<Draft>>,
}

impl MockComm {
    pub fn new(kind: ChannelKind) -> Self {
        Self {
            kind,
            sent: Mutex::new(Vec::new()),
        }
    }

    pub fn sent(&self) -> Vec<Draft> {
        lock(&self.sent).clone()
    }
}

#[async_trait]
impl CommChannel for MockComm {
    fn kind(&self) -> ChannelKind {
        self.kind
    }

    async fn send(&self, draft: &ApprovedDraft) -> Result<SentReceipt> {
        let mut sent = lock(&self.sent);
        sent.push(draft.draft().clone());
        Ok(SentReceipt::new(self.kind, format!("mock-{}", sent.len())))
    }
}

// ---- kit -------------------------------------------------------------------------------------

/// One of each mock, sharing state, plus a ready-made [`Services`].
#[derive(Clone)]
pub struct MockKit {
    pub llm: Arc<MockLlm>,
    pub agent: Arc<MockAgent>,
    pub memory: Arc<MockMemory>,
    pub store: Arc<InMemoryStore>,
    pub tracker: Arc<MockTracker>,
    pub scm: Arc<MockScm>,
    pub slack: Arc<MockComm>,
}

impl Default for MockKit {
    fn default() -> Self {
        Self::new()
    }
}

impl MockKit {
    pub fn new() -> Self {
        Self {
            llm: Arc::new(MockLlm::new()),
            agent: Arc::new(MockAgent::new("mock_agent")),
            memory: Arc::new(MockMemory::new()),
            store: Arc::new(InMemoryStore::new()),
            tracker: Arc::new(MockTracker::new(TrackerKind::Jira, Vec::new())),
            scm: Arc::new(MockScm::new(ScmKind::GitHub)),
            slack: Arc::new(MockComm::new(ChannelKind::Slack)),
        }
    }

    /// Draft-only send policy; a Jira tracker, a GitHub SCM and a Slack channel.
    pub fn services(&self) -> Services {
        Services::new(self.llm.clone(), self.memory.clone(), self.store.clone())
            .with_tracker(self.tracker.clone())
            .with_scm(self.scm.clone())
            .with_channel(self.slack.clone())
            .with_agent(self.agent.clone())
    }
}

/// One scripted agent invocation: files it writes (relative path, content) and how it ends.
#[derive(Debug, Clone, Default)]
pub struct AgentTurn {
    pub writes: Vec<(String, String)>,
    pub outcome: AgentOutcome,
}

impl AgentTurn {
    /// A successful turn that writes `writes` and returns `report`.
    pub fn success(writes: &[(&str, &str)], report: serde_json::Value) -> Self {
        Self {
            writes: writes
                .iter()
                .map(|(p, c)| ((*p).to_string(), (*c).to_string()))
                .collect(),
            outcome: AgentOutcome {
                ok: true,
                end: "success".into(),
                result: "done".into(),
                report: Some(report),
                usage: TokenUsage {
                    prompt_tokens: 1_000,
                    completion_tokens: 200,
                },
                cost: Usd::from_dollars(0.05),
                turns: 3,
                model: "mock-agent-model".into(),
                denied: Vec::new(),
            },
        }
    }
}

/// A coding agent that plays back scripted turns: writes their files into the worktree (the one
/// mock that touches disk, inside the test's own directory) and records every task it was given.
pub struct MockAgent {
    name: String,
    turns: Mutex<VecDeque<AgentTurn>>,
    tasks: Mutex<Vec<AgentTask>>,
}

impl MockAgent {
    pub fn new(name: &str) -> Self {
        Self {
            name: name.into(),
            turns: Mutex::new(VecDeque::new()),
            tasks: Mutex::new(Vec::new()),
        }
    }

    pub fn push(&self, turn: AgentTurn) {
        lock(&self.turns).push_back(turn);
    }

    pub fn tasks(&self) -> Vec<AgentTask> {
        lock(&self.tasks).clone()
    }
}

#[async_trait]
impl CodingAgent for MockAgent {
    fn name(&self) -> &str {
        &self.name
    }

    async fn run(&self, worktree: &Worktree, task: &AgentTask) -> Result<AgentOutcome> {
        lock(&self.tasks).push(task.clone());
        let turn = lock(&self.turns)
            .pop_front()
            .ok_or_else(|| RoninError::provider("mock_agent", "no scripted turn left"))?;
        for (path, content) in &turn.writes {
            let target = worktree.path.join(path);
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(target, content)?;
        }
        Ok(turn.outcome)
    }

    async fn health(&self) -> Result<String> {
        Ok("mock 1.0".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::traits::llm::ChatMessage;

    #[test]
    fn embeddings_reflect_word_overlap() {
        let cos = |a: &[f32], b: &[f32]| a.iter().zip(b).map(|(x, y)| x * y).sum::<f32>();
        let a = hashed_embedding("login rate limit", 64);
        let b = hashed_embedding("rate limit for login", 64);
        let c = hashed_embedding("unrelated pdf export", 64);
        assert!(cos(&a, &b) > cos(&a, &c));
    }

    #[tokio::test]
    async fn store_keeps_task_ids_stable() {
        let store = InMemoryStore::new();
        let first = sample_task("PROJ-1", "a");
        let id = store.upsert_task(&first).await.unwrap();
        let again = sample_task("PROJ-1", "a, renamed");
        assert_eq!(store.upsert_task(&again).await.unwrap(), id);
        assert_eq!(store.get_task(id).await.unwrap().title, "a, renamed");
    }

    #[tokio::test]
    async fn compare_and_set_claims_once() {
        let store = InMemoryStore::new();
        let run = Run::new(
            &sample_task("PROJ-1", "a"),
            crate::mode::ModeKind::Development,
            Default::default(),
        );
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
    }

    #[tokio::test]
    async fn scripted_llm() {
        let llm = MockLlm::with_script(["first"]);
        let req = ChatRequest::new(vec![ChatMessage::user("hello there")]);
        assert_eq!(llm.complete(req.clone()).await.unwrap().content, "first");
        assert_eq!(llm.complete(req).await.unwrap().content, "mock reply to: hello there");
    }

    #[tokio::test]
    async fn sample_task_has_acceptance_criteria() {
        let t = sample_task("PROJ-42", "Add login rate limit");
        assert_eq!(t.acceptance_criteria.len(), 2);
    }
}
