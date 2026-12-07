//! Runs, their resumable state machine, idempotent steps and checkpoints.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::budget::{Budget, Usage};
use crate::draft::DraftTarget;
use crate::hashing::{canonical_json, sha256_hex};
use crate::ids::{RunId, StepId, TaskId};
use crate::mode::ModeKind;
use crate::repo::RepoRef;
use crate::task::Task;
use crate::time::now;
use crate::{Result, RoninError};

str_enum! {
    /// ```text
    /// Queued → Preparing → Planning → Executing ⇄ Verifying → Packaging → Reporting → Completed
    ///            any active state → Paused | Blocked | Failed | Cancelled
    ///            Paused | Blocked → Queued   (resume: steps replay from the journal)
    /// ```
    pub enum RunState {
        Queued => "queued",
        Preparing => "preparing",
        Planning => "planning",
        Executing => "executing",
        Verifying => "verifying",
        Packaging => "packaging",
        Reporting => "reporting",
        Paused => "paused",
        Blocked => "blocked",
        Completed => "completed",
        Failed => "failed",
        Cancelled => "cancelled",
    }
}

impl RunState {
    /// No way out. `Blocked` is deliberately not terminal: a human unblocks and re-queues.
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }

    /// Doing work (holding the lane).
    pub fn is_active(self) -> bool {
        matches!(
            self,
            Self::Preparing | Self::Planning | Self::Executing | Self::Verifying | Self::Packaging | Self::Reporting
        )
    }

    pub fn can_transition_to(self, next: Self) -> bool {
        use RunState::*;
        if self.is_terminal() || self == next {
            return false;
        }
        match (self, next) {
            (_, Cancelled) => true,
            (Queued, Failed | Blocked) => true,
            (from, Failed | Blocked | Paused) => from.is_active(),
            (Paused | Blocked, Queued) => true,
            (Queued, Preparing)
            | (Preparing, Planning)
            | (Planning, Executing)
            | (Executing, Verifying)
            | (Verifying, Executing)
            | (Verifying, Packaging)
            | (Packaging, Reporting)
            | (Reporting, Completed) => true,
            _ => false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateChange {
    pub from: RunState,
    pub to: RunState,
    pub at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Run {
    pub id: RunId,
    pub task_id: TaskId,
    pub task_key: String,
    pub mode: ModeKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<RepoRef>,
    /// Scheduler lane: runs in one lane execute strictly one at a time.
    pub lane: String,
    pub state: RunState,
    pub budget: Budget,
    #[serde(default)]
    pub usage: Usage,
    /// Starts at 1; each resume increments it.
    pub attempt: u32,
    #[serde(default)]
    pub dry_run: bool,
    /// What the human asked, in their words ("is PROJ-42 going to make Friday?"). The status
    /// card's `Ask:` line; modes fall back to the task title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ask: Option<String>,
    /// Where the human wants the result: the run drafts its status card there. Still a draft;
    /// the send gate decides whether it leaves.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<DraftTarget>,
    /// Planned for later: the run stays queued until this time, then starts like any other
    /// (straight away, if Ronin was not running at the time). Kept in the store, so a plan
    /// survives restarts. `None`: as soon as its lane is free.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default)]
    pub history: Vec<StateChange>,
}

impl Run {
    pub fn new(task: &Task, mode: ModeKind, budget: Budget) -> Self {
        let at = now();
        Self {
            id: RunId::new(),
            task_id: task.id,
            task_key: task.key().to_string(),
            mode,
            repo: task.repo.clone(),
            lane: Self::lane_for(task.repo.as_ref(), mode),
            state: RunState::Queued,
            budget,
            usage: Usage::default(),
            attempt: 1,
            dry_run: false,
            ask: None,
            reply_to: None,
            start_at: None,
            created_at: at,
            updated_at: at,
            started_at: None,
            finished_at: None,
            error: None,
            summary: None,
            history: Vec::new(),
        }
    }

    /// Writers to a repo share one lane so their worktrees and branches never race. Read-only
    /// modes get a parallel lane per repo: a status question should not wait behind a long build.
    pub fn lane_for(repo: Option<&RepoRef>, mode: ModeKind) -> String {
        match repo {
            Some(repo) if mode.writes_repo() => repo.key().to_string(),
            Some(repo) => format!("{}#read", repo.key()),
            None => "no-repo".to_string(),
        }
    }

    #[must_use]
    pub fn with_dry_run(mut self, dry_run: bool) -> Self {
        self.dry_run = dry_run;
        self
    }

    #[must_use]
    pub fn with_ask(mut self, ask: impl Into<String>) -> Self {
        self.ask = Some(ask.into()).filter(|a: &String| !a.trim().is_empty());
        self
    }

    #[must_use]
    pub fn with_reply_to(mut self, target: DraftTarget) -> Self {
        self.reply_to = Some(target);
        self
    }

    /// Plans the run for `at`. A time already past means now.
    #[must_use]
    pub fn with_start_at(mut self, at: Option<DateTime<Utc>>) -> Self {
        self.start_at = at.filter(|at| *at > now());
        self
    }

    /// May the scheduler start it at `at`? Only a run planned for later says no.
    pub fn is_due(&self, at: DateTime<Utc>) -> bool {
        self.start_at.is_none_or(|start| start <= at)
    }

    pub fn transition(&mut self, to: RunState, reason: Option<String>) -> Result<()> {
        if !self.state.can_transition_to(to) {
            return Err(RoninError::InvalidTransition {
                entity: "run",
                from: self.state.to_string(),
                to: to.to_string(),
            });
        }
        let at = now();
        self.history.push(StateChange {
            from: self.state,
            to,
            at,
            reason,
        });
        if to.is_active() && self.started_at.is_none() {
            self.started_at = Some(at);
        }
        if to == RunState::Queued {
            self.attempt += 1;
        }
        if to.is_terminal() {
            self.finished_at = Some(at);
        }
        self.state = to;
        self.updated_at = at;
        Ok(())
    }
}

str_enum! {
    pub enum StepStatus {
        Pending => "pending",
        Running => "running",
        Completed => "completed",
        Failed => "failed",
        Skipped => "skipped",
    }
}

/// Identifies one step of one run by what it does, not when it ran. A resumed run that reaches
/// the same step with the same input gets the recorded output back instead of redoing the work.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct IdempotencyKey(String);

impl IdempotencyKey {
    pub fn derive<I: Serialize + ?Sized>(run_id: RunId, step: &str, input: &I) -> Result<Self> {
        let input = canonical_json(input)?;
        Ok(Self(sha256_hex(format!("{run_id}\u{1f}{step}\u{1f}{input}"))))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for IdempotencyKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Step {
    pub id: StepId,
    pub run_id: RunId,
    pub index: u32,
    pub name: String,
    pub key: IdempotencyKey,
    pub status: StepStatus,
    pub attempts: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub output: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Step {
    pub fn new(run_id: RunId, index: u32, name: impl Into<String>, key: IdempotencyKey) -> Self {
        Self {
            id: StepId::new(),
            run_id,
            index,
            name: name.into(),
            key,
            status: StepStatus::Pending,
            attempts: 0,
            started_at: None,
            finished_at: None,
            output: Value::Null,
            error: None,
        }
    }
}

/// Saved after every completed step. `data` is mode-defined resume state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Checkpoint {
    pub run_id: RunId,
    pub state: RunState,
    pub next_step: u32,
    pub usage: Usage,
    #[serde(default)]
    pub data: Value,
    pub saved_at: DateTime<Utc>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task::{ExternalRef, TrackerKind};

    fn run() -> Run {
        let task = Task::new(ExternalRef::new(TrackerKind::Jira, "PROJ-1"), "t");
        Run::new(&task, ModeKind::Development, Budget::default())
    }

    #[test]
    fn happy_path_with_one_fix_loop() {
        let mut r = run();
        for s in [
            RunState::Preparing,
            RunState::Planning,
            RunState::Executing,
            RunState::Verifying,
            RunState::Executing,
            RunState::Verifying,
            RunState::Packaging,
            RunState::Reporting,
            RunState::Completed,
        ] {
            r.transition(s, None).unwrap();
        }
        assert!(r.started_at.is_some() && r.finished_at.is_some());
        assert_eq!(r.history.len(), 9);
    }

    #[test]
    fn cannot_skip_phases_or_leave_terminal_states() {
        let mut r = run();
        assert!(r.transition(RunState::Executing, None).is_err());
        r.transition(RunState::Cancelled, None).unwrap();
        assert!(r.transition(RunState::Queued, None).is_err());
    }

    #[test]
    fn blocked_runs_resume_through_the_queue() {
        let mut r = run();
        r.transition(RunState::Preparing, None).unwrap();
        r.transition(RunState::Blocked, Some("needs access".into())).unwrap();
        assert!(r.transition(RunState::Executing, None).is_err());
        r.transition(RunState::Queued, None).unwrap();
        assert_eq!(r.attempt, 2);
    }

    #[test]
    fn idempotency_key_depends_on_run_step_and_input() {
        let id = RunId::new();
        let a = IdempotencyKey::derive(id, "plan", &serde_json::json!({"a": 1, "b": 2})).unwrap();
        let b = IdempotencyKey::derive(id, "plan", &serde_json::json!({"b": 2, "a": 1})).unwrap();
        let c = IdempotencyKey::derive(id, "plan", &serde_json::json!({"a": 2})).unwrap();
        let d = IdempotencyKey::derive(RunId::new(), "plan", &serde_json::json!({"a": 1, "b": 2})).unwrap();
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_ne!(a, d);
    }

    #[test]
    fn writers_share_a_lane_readers_do_not() {
        let repo: RepoRef = "github:acme/api".parse().unwrap();
        assert_eq!(Run::lane_for(Some(&repo), ModeKind::Development), "github:acme/api");
        assert_eq!(Run::lane_for(Some(&repo), ModeKind::BugFix), "github:acme/api");
        assert_eq!(
            Run::lane_for(Some(&repo), ModeKind::StatusReporter),
            "github:acme/api#read"
        );
    }
}
