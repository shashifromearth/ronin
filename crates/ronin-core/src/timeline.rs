//! Task timelines and history: what Ronin did for a task, in order, with times, durations and the
//! evidence behind each step.
//!
//! Nothing extra is stored. A timeline is assembled from what runs already record: the run's
//! state changes, its idempotent steps (each model call, agent run, commit, push, PR), its
//! artifacts (plan, test reports, reproduction, agent reports), its drafts, and the audit log
//! (every command with its exit code and duration, every file written, approvals, escalations,
//! and pull request updates after the PR was opened). A resumed run's timeline stays complete,
//! and the audit log's hash chain vouches for it.

use std::collections::{BTreeMap, HashMap, HashSet};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::artifact::{Artifact, ArtifactContent, ArtifactKind};
use crate::audit::{Actor, AuditAction, AuditEntry};
use crate::budget::Usd;
use crate::ids::{RunId, TaskId};
use crate::mode::ModeKind;
use crate::run::{Run, RunState, Step, StepStatus};
use crate::task::{Task, TaskKind, TaskStatus, TrackerKind};
use crate::traits::scm::FileChange;
use crate::traits::store::{ArtifactFilter, NoSqlStore, RunFilter, TaskFilter};
use crate::{Result, RoninError};

str_enum! {
    /// Where in the engineering loop an event belongs.
    pub enum Phase {
        Queue => "queue",
        Prepare => "prepare",
        Plan => "plan",
        Reproduce => "reproduce",
        Implement => "implement",
        Test => "test",
        Deliver => "deliver",
        Analyse => "analyse",
        Report => "report",
        Human => "human",
        Outcome => "outcome",
    }
}

str_enum! {
    pub enum EventKind {
        State => "state",
        Step => "step",
        Command => "command",
        File => "file",
        Agent => "agent",
        Commit => "commit",
        Push => "push",
        PullRequest => "pull_request",
        PrUpdate => "pr_update",
        Artifact => "artifact",
        Draft => "draft",
        Approval => "approval",
        Escalation => "escalation",
        Refusal => "refusal",
    }
}

str_enum! {
    pub enum EventStatus {
        Ok => "ok",
        Failed => "failed",
        Blocked => "blocked",
        Running => "running",
        Info => "info",
    }
}

/// One thing that happened.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TimelineEvent {
    pub at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    pub run_id: RunId,
    pub mode: ModeKind,
    pub phase: Phase,
    pub kind: EventKind,
    pub status: EventStatus,
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail: String,
    /// More: an artifact id (`art_…`) or a URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    /// Who did it: `ronin`, `system` or the human's name.
    pub actor: String,
}

/// How long a run spent in one phase: from its first event there to its last.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PhaseSpan {
    pub phase: Phase,
    pub started_at: DateTime<Utc>,
    pub ended_at: DateTime<Utc>,
    pub duration_ms: u64,
    pub events: usize,
}

/// The pull request a run opened, as last seen.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PrInfo {
    pub url: String,
    pub number: u64,
    /// `draft`, `open`, `merged`, `closed`.
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checks: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merged_at: Option<DateTime<Utc>>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunSummary {
    pub id: RunId,
    pub mode: ModeKind,
    pub state: RunState,
    pub dry_run: bool,
    pub attempt: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ask: Option<String>,
    /// Planned for later: it starts no earlier than this (`Run::start_at`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    pub cost: Usd,
    pub tokens: u64,
    pub llm_calls: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub phases: Vec<PhaseSpan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<PrInfo>,
    /// The branch it pushed, when it pushed one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// The files its last commit holds, when the commit recorded them (older runs did not).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<FileChange>,
}

str_enum! {
    /// Where a task stands, from everything Ronin did for it.
    pub enum Outcome {
        NotStarted => "not_started",
        Queued => "queued",
        Running => "running",
        Blocked => "blocked",
        Failed => "failed",
        Cancelled => "cancelled",
        /// Read-only work finished (a report, a review, a status card).
        Reported => "reported",
        /// A branch was pushed; the repository has no PR host.
        Delivered => "delivered",
        PrOpen => "pr_open",
        Merged => "merged",
        PrClosed => "pr_closed",
    }
}

/// The ticket as the timeline shows it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskRef {
    pub id: TaskId,
    pub tracker: TrackerKind,
    pub key: String,
    pub title: String,
    pub kind: TaskKind,
    pub status: TaskStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assignee: Option<String>,
}

impl From<&Task> for TaskRef {
    fn from(task: &Task) -> Self {
        Self {
            id: task.id,
            tracker: task.external.tracker,
            key: task.key().to_string(),
            title: task.title.clone(),
            kind: task.kind,
            status: task.status,
            url: task.external.url.clone(),
            repo: task.repo.as_ref().map(ToString::to_string),
            assignee: task.assignee.clone(),
        }
    }
}

/// Everything Ronin did for one task, across all its runs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskTimeline {
    pub task: TaskRef,
    pub outcome: Outcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<DateTime<Utc>>,
    /// First run queued to last run finished (or merged, when the PR merged later).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
    /// Time runs were actually working, summed.
    pub working_ms: u64,
    pub cost: Usd,
    pub runs: Vec<RunSummary>,
    pub events: Vec<TimelineEvent>,
}

/// One row of the history: a task and how it went.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskHistory {
    pub task: TaskRef,
    pub outcome: Outcome,
    pub runs: usize,
    pub modes: Vec<ModeKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_mode: Option<ModeKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_state: Option<RunState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_activity: Option<DateTime<Utc>>,
    pub working_ms: u64,
    pub cost: Usd,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<PrInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

/// Filters for [`history`]. Every field narrows; none set lists every task Ronin touched.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct HistoryQuery {
    /// Case-insensitive match on key, title, repo or assignee.
    pub text: Option<String>,
    pub outcome: Option<Outcome>,
    /// Tasks with at least one run in this mode.
    pub mode: Option<ModeKind>,
    /// Tasks with activity at or after this time.
    pub since: Option<DateTime<Utc>>,
    /// Include tasks Ronin pulled but never ran.
    pub include_idle: bool,
    pub limit: Option<usize>,
}

// ---- building ---------------------------------------------------------------------------------

fn ms_between(from: DateTime<Utc>, to: DateTime<Utc>) -> u64 {
    u64::try_from((to - from).num_milliseconds()).unwrap_or(0)
}

fn actor_name(actor: &Actor) -> String {
    match actor {
        Actor::Ronin { .. } => "ronin".into(),
        Actor::Human { id } => id.clone(),
        Actor::System => "system".into(),
    }
}

fn text(details: &Value, key: &str) -> String {
    match details.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

/// `edit:2:1#0` → (`edit:2:1`, 0).
fn split_attempt(name: &str) -> (&str, u32) {
    match name.rsplit_once('#') {
        Some((base, n)) => (base, n.parse().unwrap_or(0)),
        None => (name, 0),
    }
}

fn nth(text: &str) -> u32 {
    text.parse::<u32>().map_or(1, |n| n + 1)
}

/// What a step was, in words, and where it belongs.
fn describe_step(name: &str) -> (Phase, String) {
    let (base, retry) = split_attempt(name);
    let mut parts = base.split(':');
    let head = parts.next().unwrap_or_default();
    let (phase, title) = match head {
        "baseline" => (
            Phase::Prepare,
            "Ran the project's checks on the untouched branch".to_string(),
        ),
        "recon" => (Phase::Plan, "Chose the files to read".into()),
        "plan" => (Phase::Plan, "Planned the change".into()),
        "reproduce" => (
            Phase::Reproduce,
            format!("Wrote a regression test (attempt {})", nth(parts.next().unwrap_or("0"))),
        ),
        "edit" => {
            let step = nth(parts.next().unwrap_or("0"));
            let attempt = nth(parts.next().unwrap_or("0"));
            let title = if attempt > 1 {
                format!("Edited plan step {step} (attempt {attempt}, after a failed check)")
            } else {
                format!("Edited plan step {step}")
            };
            (Phase::Implement, title)
        }
        "agent" => {
            let label = parts.next().unwrap_or_default();
            let (what, n) = label.rsplit_once('-').unwrap_or((label, "0"));
            let attempt = nth(n);
            if what == "reproduce" {
                (
                    Phase::Reproduce,
                    format!("Coding agent wrote the regression test (attempt {attempt})"),
                )
            } else {
                (
                    Phase::Implement,
                    format!("Coding agent made the change (attempt {attempt})"),
                )
            }
        }
        "commit" => (Phase::Deliver, "Committed the change".into()),
        "push" => (Phase::Deliver, "Pushed the branch".into()),
        "pull_request" => (Phase::Deliver, "Opened the draft pull request".into()),
        other => (Phase::Analyse, format!("Model call: {}", other.replace('_', " "))),
    };
    if retry > 0 {
        (phase, format!("{title} (reply retried)"))
    } else {
        (phase, title)
    }
}

fn state_phase(state: RunState) -> Phase {
    match state {
        RunState::Queued => Phase::Queue,
        RunState::Preparing => Phase::Prepare,
        RunState::Planning => Phase::Plan,
        RunState::Executing => Phase::Implement,
        RunState::Verifying => Phase::Test,
        RunState::Packaging => Phase::Deliver,
        RunState::Reporting => Phase::Report,
        RunState::Paused | RunState::Blocked => Phase::Human,
        RunState::Completed | RunState::Failed | RunState::Cancelled => Phase::Outcome,
    }
}

fn state_status(state: RunState) -> EventStatus {
    match state {
        RunState::Blocked | RunState::Paused => EventStatus::Blocked,
        RunState::Failed | RunState::Cancelled => EventStatus::Failed,
        RunState::Completed => EventStatus::Ok,
        _ => EventStatus::Info,
    }
}

fn artifact_phase(kind: ArtifactKind) -> Phase {
    match kind {
        ArtifactKind::Plan => Phase::Plan,
        ArtifactKind::Patch | ArtifactKind::Commit | ArtifactKind::PullRequest => Phase::Deliver,
        ArtifactKind::TestReport => Phase::Test,
        ArtifactKind::AnalysisReport | ArtifactKind::ReviewComments => Phase::Analyse,
        _ => Phase::Report,
    }
}

/// An artifact name says more than its kind: `reproduction.txt` proves the bug.
fn artifact_title(artifact: &Artifact) -> (Phase, String) {
    let name = artifact.name.as_str();
    let phase = match name {
        "reproduction.txt" => Phase::Reproduce,
        "baseline.txt" => Phase::Prepare,
        n if n.starts_with("agent-") => Phase::Implement,
        n if n.starts_with("step-") => Phase::Implement,
        _ => artifact_phase(artifact.kind),
    };
    let title = match name {
        "plan.md" => "Wrote the plan".to_string(),
        "reproduction.txt" => "Proved the bug: the regression test fails before the fix".into(),
        "verification.txt" | "verification.json" => "Recorded the verification results".into(),
        "coverage.txt" => "Recorded test coverage".into(),
        "baseline.txt" => "Recorded the failing baseline".into(),
        "blocked.md" => "Explained why the run stopped".into(),
        "bug-found.md" => "Reported a production bug found while testing".into(),
        _ => format!("Produced {name}"),
    };
    (phase, title)
}

/// The run's PR as last seen: opened, then updated by `pr_updated` entries.
pub fn pr_info(audit: &[&AuditEntry]) -> Option<PrInfo> {
    let mut pr: Option<PrInfo> = None;
    for entry in audit {
        let d = &entry.details;
        match entry.action {
            AuditAction::PrOpened => {
                pr = Some(PrInfo {
                    url: entry.subject.clone(),
                    number: d.get("number").and_then(Value::as_u64).unwrap_or(0),
                    state: Some(text(d, "state"))
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "draft".into()),
                    checks: Some(text(d, "checks")).filter(|s| !s.is_empty() && s != "none"),
                    review: Some(text(d, "review")).filter(|s| !s.is_empty() && s != "none"),
                    merged_at: None,
                    updated_at: entry.at,
                });
            }
            AuditAction::PrUpdated => {
                let current = pr.get_or_insert_with(|| PrInfo {
                    url: entry.subject.clone(),
                    number: d.get("number").and_then(Value::as_u64).unwrap_or(0),
                    state: "open".into(),
                    checks: None,
                    review: None,
                    merged_at: None,
                    updated_at: entry.at,
                });
                let state = text(d, "state");
                if !state.is_empty() {
                    current.state = state;
                }
                current.checks = Some(text(d, "checks"))
                    .filter(|s| !s.is_empty())
                    .or(current.checks.take());
                current.review = Some(text(d, "review"))
                    .filter(|s| !s.is_empty())
                    .or(current.review.take());
                if let Some(at) = d.get("merged_at").and_then(|v| serde_json::from_value(v.clone()).ok()) {
                    current.merged_at = Some(at);
                }
                current.updated_at = entry.at;
            }
            AuditAction::PrMarkedReady => {
                if let Some(current) = pr.as_mut() {
                    current.state = "open".into();
                    current.updated_at = entry.at;
                }
            }
            _ => {}
        }
    }
    pr
}

fn event(
    run: &Run,
    at: DateTime<Utc>,
    phase: Phase,
    kind: EventKind,
    status: EventStatus,
    title: String,
) -> TimelineEvent {
    TimelineEvent {
        at,
        ended_at: None,
        duration_ms: None,
        run_id: run.id,
        mode: run.mode,
        phase,
        kind,
        status,
        title,
        detail: String::new(),
        link: None,
        actor: "ronin".into(),
    }
}

/// The events of one run, oldest first.
pub fn run_events(run: &Run, steps: &[Step], artifacts: &[Artifact], audit: &[&AuditEntry]) -> Vec<TimelineEvent> {
    let mut out = Vec::new();

    // Queued, with who asked and what: an assistant over MCP, a comment on the code host.
    let queued_by = audit.iter().find(|e| e.action == AuditAction::RunQueued).map(|e| {
        e.details
            .get("requested_by")
            .and_then(Value::as_str)
            .map_or_else(|| actor_name(&e.actor), str::to_string)
    });
    let mut queued = event(
        run,
        run.created_at,
        Phase::Queue,
        EventKind::State,
        EventStatus::Info,
        format!(
            "Queued a {} run{}{}",
            run.mode,
            if run.dry_run { " (dry run)" } else { "" },
            queued_by
                .as_deref()
                .filter(|a| *a != "ronin" && *a != "system")
                .map(|a| format!(" for {a}"))
                .unwrap_or_default()
        ),
    );
    queued.detail = run.ask.clone().unwrap_or_default();
    // Planned when it was queued (a later change of time is its own event).
    if audit
        .iter()
        .find(|e| e.action == AuditAction::RunQueued)
        .is_some_and(|e| e.details.get("start_at").is_some())
    {
        queued.title.push_str(", planned to start later");
    }
    if let Some(actor) = queued_by {
        queued.actor = actor;
    }
    out.push(queued);

    for change in &run.history {
        if change.to == RunState::Queued && change.from == RunState::Queued {
            continue;
        }
        let mut e = event(
            run,
            change.at,
            state_phase(change.to),
            EventKind::State,
            state_status(change.to),
            match change.to {
                RunState::Completed => "Run completed".to_string(),
                RunState::Failed => "Run failed".into(),
                RunState::Blocked => "Run stopped for a human".into(),
                RunState::Cancelled => "Run cancelled".into(),
                RunState::Paused => "Run paused".into(),
                RunState::Queued => format!("Back in the queue (from {})", change.from),
                to => format!("Entered {to}"),
            },
        );
        e.detail = change.reason.clone().unwrap_or_default();
        out.push(e);
    }

    for step in steps {
        let Some(started) = step.started_at.or(step.finished_at) else {
            continue;
        };
        let (phase, title) = describe_step(&step.name);
        let status = match step.status {
            StepStatus::Completed => EventStatus::Ok,
            StepStatus::Failed => EventStatus::Failed,
            StepStatus::Running | StepStatus::Pending => EventStatus::Running,
            StepStatus::Skipped => EventStatus::Info,
        };
        let mut e = event(run, started, phase, EventKind::Step, status, title);
        e.ended_at = step.finished_at;
        e.duration_ms = step.finished_at.map(|end| ms_between(started, end));
        let mut detail = Vec::new();
        if step.attempts > 1 {
            detail.push(format!("{} attempts", step.attempts));
        }
        if let Some(error) = &step.error {
            detail.push(error.clone());
        }
        e.detail = detail.join("; ");
        out.push(e);
    }

    for artifact in artifacts {
        if artifact.kind == ArtifactKind::PullRequest {
            continue; // the `pr_opened` audit entry says it, with the number
        }
        let (phase, title) = artifact_title(artifact);
        let mut e = event(
            run,
            artifact.created_at,
            phase,
            EventKind::Artifact,
            EventStatus::Info,
            title,
        );
        e.link = Some(match &artifact.content {
            ArtifactContent::Link { url } => url.clone(),
            _ => artifact.id.to_string(),
        });
        e.detail = artifact.name.clone();
        out.push(e);
    }

    for entry in audit {
        let d = &entry.details;
        let mk = |phase: Phase, kind: EventKind, status: EventStatus, title: String, detail: String| {
            let mut e = event(run, entry.at, phase, kind, status, title);
            e.detail = detail;
            e.actor = actor_name(&entry.actor);
            e
        };
        match entry.action {
            AuditAction::CommandRun => {
                let exit = d.get("exit_code").and_then(Value::as_i64);
                let timed_out = d.get("timed_out").and_then(Value::as_bool).unwrap_or(false);
                let ms = d.get("duration_ms").and_then(Value::as_u64).unwrap_or(0);
                let (status, detail) = match (timed_out, exit) {
                    (true, _) => (EventStatus::Failed, "timed out".to_string()),
                    (false, Some(0)) => (EventStatus::Ok, "passed".to_string()),
                    (false, Some(code)) => (EventStatus::Failed, format!("exit code {code}")),
                    (false, None) => (EventStatus::Failed, "did not finish".to_string()),
                };
                let mut e = mk(
                    Phase::Test,
                    EventKind::Command,
                    status,
                    format!("Ran `{}`", entry.subject),
                    detail,
                );
                let started = entry.at - chrono::Duration::milliseconds(i64::try_from(ms).unwrap_or(0));
                e.ended_at = Some(entry.at);
                e.at = started;
                e.duration_ms = Some(ms);
                out.push(e);
            }
            AuditAction::FileWritten => {
                let created = d.get("created").and_then(Value::as_bool).unwrap_or(false);
                out.push(mk(
                    Phase::Implement,
                    EventKind::File,
                    EventStatus::Ok,
                    format!("{} `{}`", if created { "Created" } else { "Changed" }, entry.subject),
                    String::new(),
                ));
            }
            AuditAction::AgentRun => {
                let agent = text(d, "agent");
                let denied = d.get("denied").and_then(Value::as_u64).unwrap_or(0);
                out.push(mk(
                    Phase::Implement,
                    EventKind::Agent,
                    if text(d, "end") == "success" {
                        EventStatus::Ok
                    } else {
                        EventStatus::Failed
                    },
                    format!("{agent} finished: {}", text(d, "end")),
                    format!(
                        "{} turn(s), {}{}{}",
                        text(d, "turns"),
                        text(d, "cost_usd"),
                        Some(text(d, "model"))
                            .filter(|m| !m.is_empty())
                            .map(|m| format!(", {m}"))
                            .unwrap_or_default(),
                        if denied > 0 {
                            format!(", {denied} tool call(s) refused")
                        } else {
                            String::new()
                        }
                    ),
                ));
            }
            AuditAction::CommitCreated => {
                out.push(mk(
                    Phase::Deliver,
                    EventKind::Commit,
                    EventStatus::Ok,
                    format!("Committed \"{}\"", text(d, "header")),
                    format!(
                        "{} on {}, {} file(s)",
                        text(d, "commit"),
                        entry.subject,
                        text(d, "files")
                    ),
                ));
            }
            AuditAction::BranchPushed => {
                out.push(mk(
                    Phase::Deliver,
                    EventKind::Push,
                    EventStatus::Ok,
                    format!("Pushed `{}`", entry.subject),
                    text(d, "repo"),
                ));
            }
            AuditAction::PrOpened => {
                let mut e = mk(
                    Phase::Deliver,
                    EventKind::PullRequest,
                    EventStatus::Ok,
                    format!("Opened draft PR #{}", text(d, "number")),
                    String::new(),
                );
                e.link = Some(entry.subject.clone());
                out.push(e);
            }
            AuditAction::PrUpdated => {
                let state = text(d, "state");
                let mut parts = Vec::new();
                for key in ["state", "checks", "review"] {
                    let v = text(d, key);
                    if !v.is_empty() {
                        parts.push(format!("{key} {v}"));
                    }
                }
                let merged = state == "merged";
                let mut e = mk(
                    if merged { Phase::Outcome } else { Phase::Human },
                    EventKind::PrUpdate,
                    match (state.as_str(), text(d, "checks").as_str()) {
                        ("merged", _) => EventStatus::Ok,
                        ("closed", _) | (_, "failing") => EventStatus::Failed,
                        _ => EventStatus::Info,
                    },
                    if merged {
                        format!("PR #{} merged", text(d, "number"))
                    } else {
                        format!("PR #{} updated", text(d, "number"))
                    },
                    parts.join(", "),
                );
                e.link = Some(entry.subject.clone());
                out.push(e);
            }
            AuditAction::PrMarkedReady => {
                out.push(mk(
                    Phase::Human,
                    EventKind::Approval,
                    EventStatus::Ok,
                    format!("Marked ready for review by {}", actor_name(&entry.actor)),
                    entry.subject.clone(),
                ));
            }
            AuditAction::DraftCreated => {
                out.push(mk(
                    Phase::Report,
                    EventKind::Draft,
                    EventStatus::Info,
                    format!("Drafted a message to {}", entry.subject),
                    "waits for a human approval".into(),
                ));
            }
            AuditAction::DraftApproved => {
                out.push(mk(
                    Phase::Human,
                    EventKind::Approval,
                    EventStatus::Ok,
                    format!("{} approved the draft to {}", actor_name(&entry.actor), entry.subject),
                    String::new(),
                ));
            }
            AuditAction::DraftRejected => {
                out.push(mk(
                    Phase::Human,
                    EventKind::Approval,
                    EventStatus::Failed,
                    format!("{} rejected the draft to {}", actor_name(&entry.actor), entry.subject),
                    text(d, "note"),
                ));
            }
            AuditAction::DraftSent => {
                out.push(mk(
                    Phase::Human,
                    EventKind::Draft,
                    EventStatus::Ok,
                    format!("Sent to {}", entry.subject),
                    String::new(),
                ));
            }
            AuditAction::DraftFailed => {
                out.push(mk(
                    Phase::Human,
                    EventKind::Draft,
                    EventStatus::Failed,
                    format!("Sending to {} failed", entry.subject),
                    text(d, "error"),
                ));
            }
            AuditAction::Escalated => {
                let reasons = d
                    .get("reasons")
                    .and_then(Value::as_array)
                    .map(|r| r.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("; "))
                    .unwrap_or_default();
                out.push(mk(
                    Phase::Human,
                    EventKind::Escalation,
                    EventStatus::Blocked,
                    "Stopped to ask a human".into(),
                    reasons,
                ));
            }
            AuditAction::SensitiveOverride => {
                out.push(mk(
                    Phase::Human,
                    EventKind::Approval,
                    EventStatus::Ok,
                    format!("Sensitive change approved by {}", text(d, "approved_by")),
                    String::new(),
                ));
            }
            AuditAction::PolicyDenied => {
                let reason = text(d, "reason");
                let event = if d.get("draft_id").is_some() {
                    // The send gate refused a draft: a human step, after the run.
                    mk(
                        Phase::Human,
                        EventKind::Refusal,
                        EventStatus::Blocked,
                        format!("Send to {} refused", entry.subject),
                        reason,
                    )
                } else if reason.contains("left uncommitted") {
                    mk(
                        Phase::Deliver,
                        EventKind::File,
                        EventStatus::Info,
                        format!("Left `{}` uncommitted", entry.subject),
                        reason,
                    )
                } else {
                    mk(
                        Phase::Implement,
                        EventKind::Refusal,
                        EventStatus::Failed,
                        format!("Refused `{}`", entry.subject),
                        reason,
                    )
                };
                out.push(event);
            }
            AuditAction::BudgetExceeded => {
                out.push(mk(
                    Phase::Human,
                    EventKind::Escalation,
                    EventStatus::Blocked,
                    "Stopped at the run budget".into(),
                    entry.subject.clone(),
                ));
            }
            AuditAction::TriggerReceived => {
                let how = match text(d, "kind").as_str() {
                    "label" => format!("label `{}`", text(d, "text")),
                    _ => format!("comment `{}`", text(d, "text").lines().next().unwrap_or_default()),
                };
                let mut e = mk(
                    Phase::Queue,
                    EventKind::State,
                    EventStatus::Info,
                    format!("Triggered by @{} with a {how} on {}", text(d, "actor"), text(d, "key")),
                    String::new(),
                );
                e.link = Some(text(d, "url")).filter(|u| !u.is_empty());
                out.push(e);
            }
            AuditAction::RunPlanned => {
                let at = text(d, "start_at");
                out.push(mk(
                    Phase::Queue,
                    EventKind::State,
                    EventStatus::Info,
                    if at.is_empty() {
                        "Set to start now".into()
                    } else {
                        "Planned to start later".into()
                    },
                    at,
                ));
            }
            _ => {}
        }
    }

    // A command belongs to the work it ran in: baseline checks to preparing, an agent's own test
    // runs to its attempt. Commands outside any step are Ronin's verification.
    let spans: Vec<(DateTime<Utc>, DateTime<Utc>, Phase)> = out
        .iter()
        .filter(|e| e.kind == EventKind::Step)
        .filter_map(|e| e.ended_at.map(|end| (e.at, end, e.phase)))
        .filter(|(_, _, phase)| matches!(phase, Phase::Prepare | Phase::Reproduce | Phase::Implement))
        .collect();
    for e in out.iter_mut().filter(|e| e.kind == EventKind::Command) {
        let end = e.ended_at.unwrap_or(e.at);
        if let Some((_, _, phase)) = spans.iter().find(|(from, to, _)| *from <= e.at && end <= *to) {
            e.phase = *phase;
        }
    }

    // Same instant: queue and state changes first, outcomes last.
    out.sort_by(|a, b| {
        a.at.cmp(&b.at)
            .then((a.kind != EventKind::State).cmp(&(b.kind != EventKind::State)))
    });
    out
}

/// Time per phase, from the work done in it. State changes are left out: the scheduler walks a
/// run through several states in the same instant before the work starts.
fn phase_spans(events: &[TimelineEvent]) -> Vec<PhaseSpan> {
    let mut spans: BTreeMap<Phase, PhaseSpan> = BTreeMap::new();
    for e in events
        .iter()
        .filter(|e| e.kind != EventKind::State && e.phase != Phase::Queue && e.phase != Phase::Outcome)
    {
        let end = e.ended_at.unwrap_or(e.at);
        spans
            .entry(e.phase)
            .and_modify(|s| {
                s.started_at = s.started_at.min(e.at);
                s.ended_at = s.ended_at.max(end);
                s.events += 1;
            })
            .or_insert(PhaseSpan {
                phase: e.phase,
                started_at: e.at,
                ended_at: end,
                duration_ms: 0,
                events: 1,
            });
    }
    let mut spans: Vec<PhaseSpan> = spans
        .into_values()
        .map(|mut s| {
            s.duration_ms = ms_between(s.started_at, s.ended_at);
            s
        })
        .collect();
    spans.sort_by_key(|s| s.started_at);
    spans
}

/// A run with its phases and PR, from its events.
pub fn summarize(run: &Run, events: &[TimelineEvent], audit: &[&AuditEntry]) -> RunSummary {
    let branch = audit
        .iter()
        .rev()
        .find(|e| e.action == AuditAction::BranchPushed)
        .map(|e| e.subject.clone());
    let files = audit
        .iter()
        .rev()
        .find(|e| e.action == AuditAction::CommitCreated)
        .and_then(|e| e.details.get("changed"))
        .and_then(|v| serde_json::from_value::<Vec<FileChange>>(v.clone()).ok())
        .unwrap_or_default();
    RunSummary {
        id: run.id,
        mode: run.mode,
        state: run.state,
        dry_run: run.dry_run,
        attempt: run.attempt,
        ask: run.ask.clone(),
        start_at: run.start_at,
        created_at: run.created_at,
        started_at: run.started_at,
        finished_at: run.finished_at,
        duration_ms: match (run.started_at, run.finished_at) {
            (Some(start), Some(end)) => Some(ms_between(start, end)),
            _ => None,
        },
        cost: run.usage.cost,
        tokens: run.usage.total_tokens(),
        llm_calls: run.usage.llm_calls,
        summary: run.summary.clone(),
        error: run.error.clone(),
        phases: phase_spans(events),
        pr: pr_info(audit),
        branch,
        files,
    }
}

/// Where a task stands, from its runs (oldest first).
pub fn outcome(runs: &[RunSummary]) -> Outcome {
    if let Some(pr) = runs.iter().rev().find_map(|r| r.pr.as_ref()) {
        match pr.state.as_str() {
            "merged" => return Outcome::Merged,
            "closed" => return Outcome::PrClosed,
            _ => {}
        }
    }
    let Some(latest) = runs.last() else {
        return Outcome::NotStarted;
    };
    match latest.state {
        RunState::Queued => Outcome::Queued,
        RunState::Blocked | RunState::Paused => Outcome::Blocked,
        RunState::Failed => Outcome::Failed,
        RunState::Cancelled => Outcome::Cancelled,
        RunState::Completed => {
            if runs.iter().any(|r| r.pr.is_some()) {
                Outcome::PrOpen
            } else if runs.iter().any(|r| r.branch.is_some()) {
                Outcome::Delivered
            } else {
                Outcome::Reported
            }
        }
        _ => Outcome::Running,
    }
}

/// Assembles a task's timeline from its runs' records. `audit` may hold other runs' entries.
pub fn build(
    task: &Task,
    runs: &[Run],
    steps: &HashMap<RunId, Vec<Step>>,
    artifacts: &[Artifact],
    audit: &[AuditEntry],
) -> TaskTimeline {
    let mut runs: Vec<&Run> = runs.iter().filter(|r| r.task_id == task.id).collect();
    runs.sort_by_key(|r| r.created_at);
    let mut events = Vec::new();
    let mut summaries = Vec::new();
    for run in &runs {
        let run_audit: Vec<&AuditEntry> = audit.iter().filter(|e| e.run_id == Some(run.id)).collect();
        let run_artifacts: Vec<Artifact> = artifacts.iter().filter(|a| a.run_id == run.id).cloned().collect();
        let run_steps = steps.get(&run.id).map(Vec::as_slice).unwrap_or_default();
        let run_events = run_events(run, run_steps, &run_artifacts, &run_audit);
        summaries.push(summarize(run, &run_events, &run_audit));
        events.extend(run_events);
    }
    events.sort_by_key(|e| e.at);
    let started_at = runs.first().map(|r| r.created_at);
    let merged = summaries
        .iter()
        .rev()
        .find_map(|r| r.pr.as_ref().and_then(|p| p.merged_at));
    let last_finish = runs.iter().filter_map(|r| r.finished_at).max();
    let finished_at = merged.max(last_finish);
    TaskTimeline {
        task: TaskRef::from(task),
        outcome: outcome(&summaries),
        started_at,
        finished_at,
        elapsed_ms: match (started_at, finished_at) {
            (Some(s), Some(f)) => Some(ms_between(s, f)),
            _ => None,
        },
        working_ms: summaries.iter().filter_map(|r| r.duration_ms).sum(),
        cost: summaries.iter().map(|r| r.cost).sum(),
        runs: summaries,
        events,
    }
}

// ---- loading ----------------------------------------------------------------------------------

/// Audit entries for the given runs, oldest first. Reads the log in pages.
pub async fn audit_for_runs(store: &dyn NoSqlStore, runs: &HashSet<RunId>) -> Result<Vec<AuditEntry>> {
    const PAGE: usize = 1_000;
    let mut out = Vec::new();
    let mut after = 0;
    loop {
        let page = store.list_audit(after, PAGE).await?;
        let Some(last) = page.last() else { break };
        after = last.seq;
        let full = page.len() == PAGE;
        out.extend(
            page.into_iter()
                .map(|sealed| sealed.entry)
                .filter(|e| e.run_id.is_some_and(|id| runs.contains(&id))),
        );
        if !full {
            break;
        }
    }
    Ok(out)
}

/// A task by its tracker key (`PROJ-42`, case-insensitive) or its id (`task_…`).
pub async fn find_task(store: &dyn NoSqlStore, key_or_id: &str) -> Result<Task> {
    let wanted = key_or_id.trim();
    if let Ok(id) = wanted.parse::<TaskId>() {
        return store.get_task(id).await;
    }
    store
        .list_tasks(&TaskFilter::default())
        .await?
        .into_iter()
        .find(|t| t.key().eq_ignore_ascii_case(wanted))
        .ok_or_else(|| RoninError::not_found("task", wanted))
}

/// One task's timeline, with every run, step, artifact and audited action.
pub async fn task_timeline(store: &dyn NoSqlStore, task: &Task) -> Result<TaskTimeline> {
    let runs = store
        .list_runs(&RunFilter {
            task_id: Some(task.id),
            ..RunFilter::default()
        })
        .await?;
    let mut steps = HashMap::new();
    for run in &runs {
        steps.insert(run.id, store.list_steps(run.id).await?);
    }
    let artifacts = store
        .list_artifacts(&ArtifactFilter {
            task_id: Some(task.id),
            ..ArtifactFilter::default()
        })
        .await?;
    let ids: HashSet<RunId> = runs.iter().map(|r| r.id).collect();
    let audit = audit_for_runs(store, &ids).await?;
    Ok(build(task, &runs, &steps, &artifacts, &audit))
}

/// Every task Ronin worked on, most recent activity first, with how it went.
pub async fn history(store: &dyn NoSqlStore, query: &HistoryQuery) -> Result<Vec<TaskHistory>> {
    let tasks = store.list_tasks(&TaskFilter::default()).await?;
    let runs = store.list_runs(&RunFilter::default()).await?;
    let ids: HashSet<RunId> = runs.iter().map(|r| r.id).collect();
    // Only what the rows need from the log: who queued, branches and PRs.
    let audit: Vec<AuditEntry> = audit_for_runs(store, &ids)
        .await?
        .into_iter()
        .filter(|e| {
            matches!(
                e.action,
                AuditAction::PrOpened | AuditAction::PrUpdated | AuditAction::PrMarkedReady | AuditAction::BranchPushed
            )
        })
        .collect();
    let mut by_task: HashMap<TaskId, Vec<&Run>> = HashMap::new();
    for run in &runs {
        by_task.entry(run.task_id).or_default().push(run);
    }
    let text = query
        .text
        .as_deref()
        .map(str::to_lowercase)
        .filter(|t| !t.trim().is_empty());
    let mut rows = Vec::new();
    for task in &tasks {
        let mut task_runs = by_task.remove(&task.id).unwrap_or_default();
        if task_runs.is_empty() && !query.include_idle {
            continue;
        }
        task_runs.sort_by_key(|r| r.created_at);
        let summaries: Vec<RunSummary> = task_runs
            .iter()
            .map(|run| {
                let run_audit: Vec<&AuditEntry> = audit.iter().filter(|e| e.run_id == Some(run.id)).collect();
                summarize(run, &[], &run_audit)
            })
            .collect();
        let task_ref = TaskRef::from(task);
        let last_activity = task_runs
            .iter()
            .map(|r| r.updated_at)
            .chain(summaries.iter().filter_map(|s| s.pr.as_ref().map(|p| p.updated_at)))
            .max();
        let mut modes: Vec<ModeKind> = task_runs.iter().map(|r| r.mode).collect();
        modes.sort();
        modes.dedup();
        let row = TaskHistory {
            outcome: outcome(&summaries),
            runs: task_runs.len(),
            latest_mode: task_runs.last().map(|r| r.mode),
            latest_state: task_runs.last().map(|r| r.state),
            started_at: task_runs.first().map(|r| r.created_at),
            last_activity,
            working_ms: summaries.iter().filter_map(|r| r.duration_ms).sum(),
            cost: summaries.iter().map(|r| r.cost).sum(),
            pr: summaries.iter().rev().find_map(|r| r.pr.clone()),
            summary: task_runs
                .iter()
                .rev()
                .find_map(|r| r.summary.clone().or_else(|| r.error.clone())),
            modes,
            task: task_ref,
        };
        if let Some(text) = &text {
            let hay = format!(
                "{} {} {} {}",
                row.task.key,
                row.task.title,
                row.task.repo.as_deref().unwrap_or_default(),
                row.task.assignee.as_deref().unwrap_or_default()
            )
            .to_lowercase();
            if !hay.contains(text.trim()) {
                continue;
            }
        }
        if query.outcome.is_some_and(|o| o != row.outcome)
            || query.mode.is_some_and(|m| !row.modes.contains(&m))
            || query
                .since
                .is_some_and(|since| row.last_activity.is_none_or(|at| at < since))
        {
            continue;
        }
        rows.push(row);
    }
    rows.sort_by(|a, b| b.last_activity.cmp(&a.last_activity).then(a.task.key.cmp(&b.task.key)));
    if let Some(limit) = query.limit {
        rows.truncate(limit);
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::budget::Budget;
    use crate::mock::sample_task;
    use crate::run::IdempotencyKey;

    #[test]
    fn steps_read_as_engineering_work() {
        assert_eq!(describe_step("baseline").0, Phase::Prepare);
        assert_eq!(describe_step("plan"), (Phase::Plan, "Planned the change".into()));
        assert_eq!(
            describe_step("reproduce:1"),
            (Phase::Reproduce, "Wrote a regression test (attempt 2)".into())
        );
        assert_eq!(
            describe_step("edit:0:0"),
            (Phase::Implement, "Edited plan step 1".into())
        );
        assert_eq!(
            describe_step("edit:2:1"),
            (
                Phase::Implement,
                "Edited plan step 3 (attempt 2, after a failed check)".into()
            )
        );
        assert_eq!(
            describe_step("agent:implement-1"),
            (Phase::Implement, "Coding agent made the change (attempt 2)".into())
        );
        assert_eq!(describe_step("agent:reproduce-0").0, Phase::Reproduce);
        assert_eq!(describe_step("pull_request").0, Phase::Deliver);
        assert_eq!(describe_step("plan#1").1, "Planned the change (reply retried)");
        assert_eq!(describe_step("triage").1, "Model call: triage");
    }

    fn entry(run: &Run, action: AuditAction, subject: &str, details: Value) -> AuditEntry {
        AuditEntry::new(Actor::Ronin { run_id: Some(run.id) }, action, subject)
            .with_run(run.id)
            .with_task(run.task_id)
            .with_details(details)
    }

    /// A development run that went all the way to a draft PR.
    fn delivered() -> (Task, Run, Vec<Step>, Vec<AuditEntry>) {
        let task = sample_task("PROJ-1", "Fix the login redirect");
        let mut run = Run::new(&task, ModeKind::Development, Budget::default()).with_ask("Fix it please");
        for state in [
            RunState::Preparing,
            RunState::Planning,
            RunState::Executing,
            RunState::Verifying,
            RunState::Packaging,
            RunState::Reporting,
            RunState::Completed,
        ] {
            run.transition(state, None).expect("valid transition");
        }
        let mut step = Step::new(
            run.id,
            0,
            "plan",
            IdempotencyKey::derive(run.id, "plan", &1).expect("key"),
        );
        step.status = StepStatus::Completed;
        step.started_at = Some(run.created_at);
        step.finished_at = Some(run.created_at + chrono::Duration::milliseconds(1_500));
        let url = "https://github.com/acme/api/pull/7";
        let audit = vec![
            entry(
                &run,
                AuditAction::CommandRun,
                "cargo test",
                json!({"exit_code": 0, "duration_ms": 2_000, "timed_out": false}),
            ),
            entry(
                &run,
                AuditAction::CommandRun,
                "cargo clippy",
                json!({"exit_code": 1, "duration_ms": 10}),
            ),
            entry(
                &run,
                AuditAction::CommitCreated,
                "ronin/proj-1",
                json!({"commit": "abc", "header": "fix: it", "files": 1,
                       "changed": [{"path": "src/lib.rs", "kind": "modified", "insertions": 3, "deletions": 1}]}),
            ),
            entry(
                &run,
                AuditAction::BranchPushed,
                "ronin/proj-1",
                json!({"repo": "acme/api"}),
            ),
            entry(&run, AuditAction::PrOpened, url, json!({"number": 7})),
        ];
        let mut audit = audit;
        for (i, e) in audit.iter_mut().enumerate() {
            e.at = run.created_at + chrono::Duration::seconds(5 + i64::try_from(i).expect("small"));
        }
        (task, run, vec![step], audit)
    }

    #[test]
    fn a_triggered_run_names_who_asked_and_how() {
        let (task, run, steps, mut audit) = delivered();
        let mut queued = entry(
            &run,
            AuditAction::RunQueued,
            "q",
            json!({"requested_by": "github:alice"}),
        );
        queued.actor = Actor::System;
        queued.at = run.created_at;
        let mut trigger = entry(
            &run,
            AuditAction::TriggerReceived,
            "github:acme/api/comment/9",
            json!({"kind": "comment", "actor": "alice", "key": "acme/api#17", "text": "/ronin fix
please",
                   "url": "https://github.com/acme/api/issues/17#issuecomment-9"}),
        );
        trigger.at = run.created_at;
        audit.splice(0..0, [queued, trigger]);
        let mut steps_by_run = HashMap::new();
        steps_by_run.insert(run.id, steps);
        let t = build(&task, std::slice::from_ref(&run), &steps_by_run, &[], &audit);
        assert_eq!(t.events[0].title, "Queued a development run for github:alice");
        let e = t
            .events
            .iter()
            .find(|e| e.title.starts_with("Triggered by"))
            .expect("a trigger event");
        assert_eq!(
            e.title,
            "Triggered by @alice with a comment `/ronin fix` on acme/api#17"
        );
        assert!(e.link.as_deref().is_some_and(|l| l.ends_with("issuecomment-9")));
    }

    #[test]
    fn a_delivered_run_reads_from_queue_to_draft_pr() {
        let (task, run, steps, audit) = delivered();
        let mut steps_by_run = HashMap::new();
        steps_by_run.insert(run.id, steps);
        let t = build(&task, std::slice::from_ref(&run), &steps_by_run, &[], &audit);

        assert_eq!(t.outcome, Outcome::PrOpen);
        assert_eq!(t.task.key, "PROJ-1");
        assert_eq!(t.runs.len(), 1);
        let summary = &t.runs[0];
        assert_eq!(summary.branch.as_deref(), Some("ronin/proj-1"));
        let files: Vec<(&str, u32)> = summary.files.iter().map(|f| (f.path.as_str(), f.insertions)).collect();
        assert_eq!(files, [("src/lib.rs", 3)]);
        let pr = summary.pr.as_ref().expect("a PR");
        assert_eq!((pr.number, pr.state.as_str()), (7, "draft"));

        let titles: Vec<&str> = t.events.iter().map(|e| e.title.as_str()).collect();
        assert_eq!(titles.first(), Some(&"Queued a development run"));
        assert_eq!(t.events[0].detail, "Fix it please");
        for wanted in [
            "Planned the change",
            "Ran `cargo test`",
            "Pushed `ronin/proj-1`",
            "Opened draft PR #7",
            "Run completed",
        ] {
            assert!(titles.contains(&wanted), "missing {wanted:?} in {titles:#?}");
        }
        let test = t
            .events
            .iter()
            .find(|e| e.title == "Ran `cargo test`")
            .expect("test event");
        assert_eq!(
            (test.status, test.duration_ms, test.detail.as_str()),
            (EventStatus::Ok, Some(2_000), "passed")
        );
        let lint = t
            .events
            .iter()
            .find(|e| e.title == "Ran `cargo clippy`")
            .expect("lint event");
        assert_eq!(
            (lint.status, lint.detail.as_str()),
            (EventStatus::Failed, "exit code 1")
        );
        // A command's event starts when the command did, not when it was logged.
        assert_eq!(
            test.at + chrono::Duration::milliseconds(2_000),
            test.ended_at.expect("end")
        );
        let plan = t
            .events
            .iter()
            .find(|e| e.title == "Planned the change")
            .expect("plan event");
        assert_eq!(plan.duration_ms, Some(1_500));

        let phases: Vec<Phase> = summary.phases.iter().map(|p| p.phase).collect();
        for wanted in [Phase::Plan, Phase::Test, Phase::Deliver] {
            assert!(phases.contains(&wanted), "missing {wanted} in {phases:?}");
        }
        assert!(!phases.contains(&Phase::Queue) && !phases.contains(&Phase::Outcome));
    }

    #[test]
    fn commands_take_the_phase_of_the_step_they_ran_in() {
        let (task, run, mut steps, audit) = delivered();
        // The baseline step ran from +3s to +8s: `cargo test` (+3s..+5s) and `cargo clippy` ran in it.
        let key = IdempotencyKey::derive(run.id, "baseline", &1).expect("key");
        let mut baseline = Step::new(run.id, 1, "baseline", key);
        baseline.status = StepStatus::Completed;
        baseline.started_at = Some(run.created_at + chrono::Duration::seconds(3));
        baseline.finished_at = Some(run.created_at + chrono::Duration::seconds(8));
        steps.push(baseline);
        let mut steps_by_run = HashMap::new();
        steps_by_run.insert(run.id, steps);
        let t = build(&task, std::slice::from_ref(&run), &steps_by_run, &[], &audit);
        let phase_of = |title: &str| t.events.iter().find(|e| e.title == title).expect(title).phase;
        assert_eq!(phase_of("Ran `cargo test`"), Phase::Prepare);
        assert_eq!(phase_of("Ran `cargo clippy`"), Phase::Prepare);
        let phases: Vec<Phase> = t.runs[0].phases.iter().map(|p| p.phase).collect();
        assert!(
            !phases.contains(&Phase::Test),
            "no verification ran outside a step: {phases:?}"
        );
        // State changes do not stretch phases: planning lasted as long as its step.
        let plan = t.runs[0].phases.iter().find(|p| p.phase == Phase::Plan).expect("plan");
        assert_eq!(plan.duration_ms, 1_500);
    }

    #[test]
    fn refusals_read_by_what_was_refused() {
        let (task, run, _, mut audit) = delivered();
        let at = run.finished_at.expect("finished") + chrono::Duration::seconds(30);
        for (subject, details) in [
            (
                "slack:#eng",
                json!({"draft_id": "d", "reason": "send policy: draft is pending, not approved"}),
            ),
            (
                "Cargo.lock",
                json!({"reason": "regenerated by a command; left uncommitted"}),
            ),
            ("src/auth.rs", json!({"reason": "outside the tester contract"})),
        ] {
            let mut e = entry(&run, AuditAction::PolicyDenied, subject, details);
            e.at = at;
            audit.push(e);
        }
        let t = build(&task, std::slice::from_ref(&run), &HashMap::new(), &[], &audit);
        let find = |title: &str| t.events.iter().find(|e| e.title == title).expect(title);
        let send = find("Send to slack:#eng refused");
        assert_eq!((send.phase, send.status), (Phase::Human, EventStatus::Blocked));
        assert_eq!(find("Left `Cargo.lock` uncommitted").status, EventStatus::Info);
        assert_eq!(find("Refused `src/auth.rs`").status, EventStatus::Failed);
    }

    #[test]
    fn pr_updates_move_the_outcome() {
        let (task, run, _, mut audit) = delivered();
        let url = "https://github.com/acme/api/pull/7";
        audit.push(entry(
            &run,
            AuditAction::PrUpdated,
            url,
            json!({"number": 7, "state": "open", "checks": "failing"}),
        ));
        let t = build(&task, std::slice::from_ref(&run), &HashMap::new(), &[], &audit);
        let pr = t.runs[0].pr.as_ref().expect("pr");
        assert_eq!((pr.state.as_str(), pr.checks.as_deref()), ("open", Some("failing")));
        assert_eq!(t.outcome, Outcome::PrOpen);
        let update = t
            .events
            .iter()
            .find(|e| e.kind == EventKind::PrUpdate)
            .expect("update event");
        assert_eq!(update.status, EventStatus::Failed);

        let merged_at = run.finished_at.expect("finished") + chrono::Duration::hours(3);
        audit.push(entry(
            &run,
            AuditAction::PrUpdated,
            url,
            json!({"number": 7, "state": "merged", "review": "approved", "merged_at": merged_at}),
        ));
        let t = build(&task, std::slice::from_ref(&run), &HashMap::new(), &[], &audit);
        let pr = t.runs[0].pr.as_ref().expect("pr");
        assert_eq!(pr.state, "merged");
        assert_eq!(
            pr.checks.as_deref(),
            Some("failing"),
            "an update without checks keeps the last seen"
        );
        assert_eq!(pr.review.as_deref(), Some("approved"));
        assert_eq!(t.outcome, Outcome::Merged);
        assert_eq!(t.finished_at, Some(merged_at), "the task finished when its PR merged");
        assert!(
            t.events
                .iter()
                .any(|e| e.title == "PR #7 merged" && e.phase == Phase::Outcome)
        );
    }

    fn summary(state: RunState, pr: Option<&str>, branch: bool) -> RunSummary {
        let task = sample_task("PROJ-2", "x");
        let run = Run::new(&task, ModeKind::Development, Budget::default());
        let mut s = summarize(&run, &[], &[]);
        s.state = state;
        s.branch = branch.then(|| "ronin/x".to_string());
        s.pr = pr.map(|state| PrInfo {
            url: "u".into(),
            number: 1,
            state: state.into(),
            checks: None,
            review: None,
            merged_at: None,
            updated_at: run.created_at,
        });
        s
    }

    #[test]
    fn outcomes_follow_the_latest_run_and_the_pr() {
        assert_eq!(outcome(&[]), Outcome::NotStarted);
        assert_eq!(outcome(&[summary(RunState::Queued, None, false)]), Outcome::Queued);
        assert_eq!(outcome(&[summary(RunState::Executing, None, false)]), Outcome::Running);
        assert_eq!(outcome(&[summary(RunState::Blocked, None, false)]), Outcome::Blocked);
        assert_eq!(outcome(&[summary(RunState::Completed, None, false)]), Outcome::Reported);
        assert_eq!(outcome(&[summary(RunState::Completed, None, true)]), Outcome::Delivered);
        // A failed first attempt does not hide the PR a later one opened.
        assert_eq!(
            outcome(&[
                summary(RunState::Failed, None, false),
                summary(RunState::Completed, Some("draft"), true)
            ]),
            Outcome::PrOpen
        );
        // Once merged, a later failed run does not change where the task stands.
        assert_eq!(
            outcome(&[
                summary(RunState::Completed, Some("merged"), true),
                summary(RunState::Failed, None, false)
            ]),
            Outcome::Merged
        );
        assert_eq!(
            outcome(&[summary(RunState::Completed, Some("closed"), true)]),
            Outcome::PrClosed
        );
    }
}
