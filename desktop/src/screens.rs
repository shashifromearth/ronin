//! The Task, Review and History screens, built from Ronin's own task timeline.
//!
//! Everything here is a pure function of a [`TaskTimeline`] (and the task it belongs to), so the
//! sample tasks and real ones go through the same code, and the tests need no engine.

use std::collections::BTreeMap;

use chrono::{DateTime, Local, Utc};
use ronin_core::mode::ModeKind;
use ronin_core::run::RunState;
use ronin_core::safety::{FileClass, areas_for, module_of};
use ronin_core::task::{Task, TrackerKind};
use ronin_core::timeline::{
    EventKind, EventStatus, Outcome, Phase, RunSummary, TaskHistory, TaskTimeline, TimelineEvent,
};
use serde::Serialize;

use crate::today::{Job, STEPS, ago, local_time, plain, project_name, short_key, step_of, why_stuck};

// ---- shared ------------------------------------------------------------------------------------

/// The newest run that was not a CLI preview.
fn latest(t: &TaskTimeline) -> Option<&RunSummary> {
    t.runs.iter().rev().find(|r| !r.dry_run)
}

/// The newest run that opened a PR, with it.
fn latest_pr(t: &TaskTimeline) -> Option<&RunSummary> {
    t.runs.iter().rev().find(|r| !r.dry_run && r.pr.is_some())
}

fn minutes(ms: u64) -> u64 {
    ms.div_ceil(60_000)
}

fn no_ticks(text: &str) -> String {
    text.replace('`', "")
}

/// The project a task belongs to, as people say it.
fn project_of(repo: Option<&str>) -> Option<String> {
    let repo = repo?;
    let name = repo.rsplit(['/', ':']).next().unwrap_or(repo);
    (!name.is_empty()).then(|| project_name(name))
}

/// `Ask:`, `Done:`, `Proof:`, `Risks:`, `Next:` blocks of a run's summary, each item without its
/// bullet. Lines that continue an item are joined to it.
pub fn summary_sections(summary: &str) -> BTreeMap<String, Vec<String>> {
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut current: Option<String> = None;
    for line in summary.lines() {
        if line.starts_with("RONIN_DONE") {
            break;
        }
        let (head, rest) = match line.split_once(':') {
            Some((h, r)) if !h.starts_with(' ') && !h.is_empty() && h.chars().all(|c| c.is_ascii_alphabetic()) => {
                (Some(h.to_string()), r)
            }
            _ => (None, line),
        };
        if let Some(h) = &head {
            current = Some(h.clone());
        }
        let Some(section) = &current else { continue };
        let item = rest.trim();
        if item.is_empty() {
            continue;
        }
        let items = out.entry(section.clone()).or_default();
        match item.strip_prefix("- ") {
            Some(new) => items.push(new.to_string()),
            None if head.is_none() && !items.is_empty() => {
                let last = items.last_mut().expect("not empty");
                last.push(' ');
                last.push_str(item);
            }
            None => items.push(item.to_string()),
        }
    }
    out
}

// ---- Task --------------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Line {
    pub at: String,
    pub text: String,
    pub detail: String,
    /// `ok`, `failed`, `blocked`, `running` or `info`.
    pub status: EventStatus,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct StepView {
    pub label: &'static str,
    /// `done`, `now`, `next` or `stopped`.
    pub status: &'static str,
    pub lines: Vec<Line>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TaskView {
    pub key: String,
    pub tracker: TrackerKind,
    pub short_key: String,
    pub title: String,
    pub job: &'static str,
    pub mode: ModeKind,
    pub project: Option<String>,
    pub url: Option<String>,
    /// `not_started`, `planned` (waiting for its start time), `queued`, `working`, `stuck`,
    /// `waiting` (for the reviewer) or `done`.
    pub state: &'static str,
    /// When a planned task starts, as a person says it: `14:30`, `tomorrow 09:00`.
    pub at: Option<String>,
    pub headline: String,
    /// What Ronin took the task to mean, in plain words.
    pub understood: String,
    /// What it will do about it.
    pub approach: &'static str,
    /// What a person told it on top of the task, if anyone did.
    pub told: Option<String>,
    pub step: usize,
    pub steps: Vec<StepView>,
    pub run_id: Option<String>,
    pub minutes: Option<u64>,
    pub pr_url: Option<String>,
    pub why: Option<String>,
    pub retry: bool,
}

/// Which of the six steps an event belongs to.
fn step_of_phase(phase: Phase) -> usize {
    match phase {
        Phase::Queue | Phase::Prepare => 0,
        Phase::Plan | Phase::Analyse => 1,
        Phase::Reproduce | Phase::Implement => 2,
        Phase::Test => 3,
        Phase::Deliver | Phase::Report => 4,
        Phase::Human | Phase::Outcome => 5,
    }
}

/// Bookkeeping a person doesn't need: state changes, files the run produced, model calls.
fn technical(e: &TimelineEvent) -> bool {
    match e.kind {
        EventKind::State => e.status != EventStatus::Failed && e.phase != Phase::Outcome,
        EventKind::Artifact => !e.title.starts_with("Proved the bug"),
        EventKind::Step => e.title.starts_with("Model call") || e.title.contains("(reply retried)"),
        _ => false,
    }
}

/// An event in words an operator reads.
fn line(e: &TimelineEvent) -> Line {
    let (text, detail) = match e.kind {
        EventKind::Command => {
            let cmd = no_ticks(e.title.trim_start_matches("Ran "));
            let what = if e.status == EventStatus::Ok {
                "passed"
            } else {
                "did not pass"
            };
            (format!("Ran the project's checks: {what}"), cmd)
        }
        EventKind::Agent => {
            let name = agent_name(e.title.split_whitespace().next().unwrap_or_default());
            let text = if e.status == EventStatus::Ok {
                format!("{name} finished its part")
            } else {
                format!("{name} did not finish its part")
            };
            (text, e.detail.clone())
        }
        EventKind::Refusal => (format!("Stopped: {}", no_ticks(&e.title)), e.detail.clone()),
        _ => (no_ticks(&e.title), no_ticks(&e.detail)),
    };
    Line {
        at: local_time(e.at),
        text,
        detail,
        status: e.status,
    }
}

const APPROACH: [(Job, &str); 5] = [
    (
        Job::FixBug,
        "Find the cause, prove it with a test that fails, fix the code, run the checks, and open a draft for your reviewer.",
    ),
    (
        Job::Change,
        "Make the change in a separate branch, run the checks, and open a draft for your reviewer.",
    ),
    (
        Job::AddChecks,
        "Write automatic checks only (no product code), run them, and open a draft for your reviewer.",
    ),
    (
        Job::WriteDocs,
        "Write or update the documentation only, and open a draft for your reviewer.",
    ),
    (
        Job::Answer,
        "Read the code and write an answer. It changes nothing; you post the answer.",
    ),
];

fn approach(job: Job) -> &'static str {
    APPROACH.iter().find(|(j, _)| *j == job).map_or("", |(_, a)| a)
}

/// The task screen. `task` is the tracker's task (for the description and labels).
pub fn task_view(task: &Task, t: &TaskTimeline, now: DateTime<Utc>) -> TaskView {
    let job = Job::of(task);
    let run = latest(t);
    let pr = latest_pr(t).and_then(|r| r.pr.as_ref());
    let pr_live = pr.is_some_and(|p| p.state == "draft" || p.state == "open");
    let planned = run
        .filter(|r| r.state == RunState::Queued)
        .and_then(|r| r.start_at)
        .filter(|at| *at > now)
        .map(|at| crate::schedule::when(at, now.with_timezone(&Local)));
    let (state, step, headline) = match run.map(|r| r.state) {
        None => ("not_started", 0, "Ronin hasn't started this task.".to_string()),
        Some(RunState::Queued) if planned.is_some() => {
            let at = planned.as_deref().unwrap_or_default();
            let words = if at.starts_with(|c: char| c.is_ascii_digit()) {
                format!("at {at}")
            } else {
                at.to_string()
            };
            (
                "planned",
                0,
                format!("Planned: Ronin starts this task {words}. Keep the computer on."),
            )
        }
        Some(RunState::Queued) => (
            "queued",
            0,
            "Waiting its turn: Ronin does one task at a time per project.".into(),
        ),
        Some(s) if s.is_active() => {
            let step = step_of(s).unwrap_or(0);
            (
                "working",
                step,
                format!("Step {} of 6: {}", step + 1, STEPS[step].to_lowercase()),
            )
        }
        Some(s @ (RunState::Blocked | RunState::Paused | RunState::Failed)) => {
            let step = run
                .and_then(|r| {
                    t.events
                        .iter()
                        .rev()
                        .find(|e| e.run_id == r.id && e.kind != EventKind::State)
                })
                .map_or(0, |e| step_of_phase(e.phase).min(4));
            let words = if s == RunState::Failed {
                "Ronin couldn't finish."
            } else {
                "Ronin stopped and needs a person."
            };
            ("stuck", step, words.to_string())
        }
        Some(RunState::Completed) if pr_live => (
            "waiting",
            5,
            "Done. It's with your reviewer now: nothing reaches the project until they approve.".into(),
        ),
        Some(RunState::Completed) if job == Job::Answer => {
            ("done", 5, "Done. The answer is on Today, ready to post.".into())
        }
        Some(_) => ("done", 5, "Finished.".into()),
    };
    let mut steps: Vec<StepView> = STEPS
        .iter()
        .enumerate()
        .map(|(i, label)| StepView {
            label,
            status: if i < step || state == "done" {
                "done"
            } else if i == step && state == "working" {
                "now"
            } else if i == step && state == "stuck" {
                "stopped"
            } else if i == step && state == "waiting" {
                "now"
            } else {
                "next"
            },
            lines: Vec::new(),
        })
        .collect();
    if let Some(r) = run {
        for e in t.events.iter().filter(|e| e.run_id == r.id && !technical(e)) {
            steps[step_of_phase(e.phase)].lines.push(line(e));
        }
        // Human steps after the run (PR marked ready, replies sent) belong to the last step.
        for e in t
            .events
            .iter()
            .filter(|e| e.run_id != r.id && e.phase == Phase::Human && e.at > r.created_at)
        {
            steps[5].lines.push(line(e));
        }
    }
    let description = plain(&task.description);
    let understood = if description.is_empty() {
        format!("The task is: {}.", task.title.trim_end_matches(['.', '?']))
    } else {
        description
    };
    let started = run.and_then(|r| r.started_at);
    let finished = run.and_then(|r| r.finished_at);
    let minutes = match (started, finished) {
        (Some(s), Some(f)) => Some(minutes((f - s).num_milliseconds().max(0) as u64)),
        (Some(s), None) => Some(minutes((now - s).num_milliseconds().max(0) as u64)),
        _ => None,
    };
    TaskView {
        key: task.external.key.clone(),
        tracker: task.external.tracker,
        short_key: short_key(task),
        title: task.title.clone(),
        job: job.label(),
        mode: run.map_or(job.mode(), |r| r.mode),
        project: project_of(task.repo.as_ref().map(ToString::to_string).as_deref()),
        url: task.external.url.clone(),
        state,
        at: planned,
        headline,
        understood,
        approach: approach(job),
        told: run.and_then(|r| r.ask.clone()).filter(|a| !a.trim().is_empty()),
        step,
        steps,
        run_id: run.map(|r| r.id.to_string()),
        minutes,
        pr_url: pr.filter(|_| pr_live).map(|p| p.url.clone()),
        why: (state == "stuck").then(|| {
            let error = run.and_then(|r| r.error.clone()).unwrap_or_default();
            let base = why_stuck(run.map_or(RunState::Failed, |r| r.state));
            if error.is_empty() {
                base
            } else {
                format!("{base} Ronin said: {}", first_sentence(&error))
            }
        }),
        retry: run.is_some_and(|r| matches!(r.state, RunState::Blocked | RunState::Paused)),
    }
}

fn first_sentence(text: &str) -> String {
    let line = text.lines().find(|l| !l.trim().is_empty()).unwrap_or_default().trim();
    let end = line.find(". ").map_or(line.len(), |i| i + 1);
    let s: String = line[..end].chars().take(220).collect();
    if s.len() < line[..end].len() {
        format!("{s}…")
    } else {
        s
    }
}

// ---- Review ------------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FileRow {
    pub path: String,
    /// `added`, `modified`, `deleted` or `renamed`.
    pub change: String,
    pub plus: u32,
    pub minus: u32,
    /// `auth`, `payments`, `migrations`, `ci/secrets` or `public API`, when the path is one.
    pub sensitive: Option<String>,
    pub test: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CheckRow {
    pub command: String,
    pub ok: bool,
    pub detail: String,
    /// Before the change (the untouched branch) or after it.
    pub when: &'static str,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Package {
    pub key: String,
    pub tracker: TrackerKind,
    pub short_key: String,
    pub title: String,
    pub job: &'static str,
    pub mode: ModeKind,
    pub project: Option<String>,
    pub task_url: Option<String>,
    pub pr_url: String,
    pub pr_number: u64,
    /// `draft` (waiting for the reviewer) or `open` (approved for review).
    pub pr_state: String,
    pub host_checks: Option<String>,
    pub opened: String,
    /// `low`, `medium` or `high`.
    pub risk: &'static str,
    pub risk_why: Vec<String>,
    pub first_look: Option<FileRow>,
    pub first_look_why: String,
    pub files: Vec<FileRow>,
    /// "2 file(s), +12/-0" when the run recorded the count but not the names.
    pub files_note: Option<String>,
    pub what: Vec<String>,
    pub ronin_risks: Vec<String>,
    pub checks: Vec<CheckRow>,
    /// A test failed before the change and passes after it.
    pub proved: bool,
    pub agent: Option<String>,
    pub minutes: u64,
    pub told: Option<String>,
}

fn area_word(path: &str) -> Option<String> {
    areas_for(path).first().map(ToString::to_string)
}

/// The review package for a task whose newest PR is still a draft or open; `None` otherwise.
pub fn package(task: Option<&Task>, t: &TaskTimeline, now: DateTime<Utc>) -> Option<Package> {
    let run = latest_pr(t)?;
    let pr = run.pr.as_ref()?;
    if pr.state != "draft" && pr.state != "open" {
        return None;
    }
    let files: Vec<FileRow> = run
        .files
        .iter()
        .map(|f| FileRow {
            path: f.path.clone(),
            change: f.kind.to_string(),
            plus: f.insertions,
            minus: f.deletions,
            sensitive: area_word(&f.path),
            test: FileClass::of(&f.path) == FileClass::Test,
        })
        .collect();
    let sections = run.summary.as_deref().map(summary_sections).unwrap_or_default();
    let get = |k: &str| sections.get(k).cloned().unwrap_or_default();
    let done = get("Done");
    let files_note = if files.is_empty() {
        done.iter()
            .find_map(|d| d.rsplit_once(": ").map(|(_, r)| r).filter(|r| r.contains("file(s)")))
            .map(|r| r.trim_end_matches('.').to_string())
    } else {
        None
    };
    let what: Vec<String> = done
        .iter()
        .filter(|d| !d.starts_with("Prepared worktree"))
        .map(|d| no_ticks(d))
        .collect();
    let ronin_risks: Vec<String> = get("Risks").iter().map(|r| no_ticks(r)).collect();
    let events: Vec<&TimelineEvent> = t.events.iter().filter(|e| e.run_id == run.id).collect();
    let baseline_at = events
        .iter()
        .find(|e| e.kind == EventKind::Step && e.phase == Phase::Prepare)
        .map(|e| e.at);
    let mut checks: Vec<CheckRow> = events
        .iter()
        .filter(|e| e.kind == EventKind::Command)
        .map(|e| CheckRow {
            command: no_ticks(e.title.trim_start_matches("Ran ")),
            ok: e.status == EventStatus::Ok,
            detail: e.detail.clone(),
            when: if e.phase == Phase::Prepare || baseline_at.is_some_and(|b| e.at <= b) {
                "before"
            } else {
                "after"
            },
        })
        .collect();
    // The last result of each command is what the reviewer gets; earlier tries stay on History.
    let last_after: Vec<CheckRow> = {
        let mut seen = Vec::new();
        let mut out = Vec::new();
        for c in checks.iter().rev().filter(|c| c.when == "after") {
            if !seen.contains(&c.command) {
                seen.push(c.command.clone());
                out.push(c.clone());
            }
        }
        out.reverse();
        out
    };
    let proved = events.iter().any(|e| e.title.starts_with("Proved the bug"));
    checks.retain(|c| c.when == "before");
    checks.extend(last_after.iter().cloned());
    let agent = events
        .iter()
        .find(|e| e.kind == EventKind::Agent)
        .and_then(|e| e.title.split_whitespace().next())
        .map(agent_name);

    let mut risk_why = Vec::new();
    let sensitive: Vec<&FileRow> = files.iter().filter(|f| f.sensitive.is_some()).collect();
    for f in &sensitive {
        risk_why.push(format!(
            "Touches {} code: {}",
            f.sensitive.as_deref().unwrap_or_default(),
            f.path
        ));
    }
    let failing: Vec<&CheckRow> = last_after.iter().filter(|c| !c.ok).collect();
    if !failing.is_empty() {
        risk_why.push(format!("A check still fails after the change: {}", failing[0].command));
    }
    if last_after.is_empty() {
        risk_why.push("No checks ran after the change.".into());
    }
    let mut modules: Vec<String> = files.iter().map(|f| module_of(&f.path)).collect();
    modules.sort();
    modules.dedup();
    let wide = files.len() > 8 || modules.len() > 3;
    if wide {
        risk_why.push(format!(
            "A wide change: {} files in {} parts of the project.",
            files.len(),
            modules.len()
        ));
    }
    if !ronin_risks.is_empty() {
        risk_why.push(format!("Ronin noted {} thing(s) to check (below).", ronin_risks.len()));
    }
    let risk = if !sensitive.is_empty() || !failing.is_empty() {
        "high"
    } else if wide || last_after.is_empty() || !ronin_risks.is_empty() {
        "medium"
    } else {
        "low"
    };
    let (first_look, first_look_why) = if let Some(f) = sensitive.first() {
        (
            Some((*f).clone()),
            format!("It touches {} code.", f.sensitive.as_deref().unwrap_or_default()),
        )
    } else if let Some(f) = files
        .iter()
        .filter(|f| !f.test && FileClass::of(&f.path) == FileClass::Code)
        .max_by_key(|f| f.plus + f.minus)
    {
        (Some(f.clone()), "The biggest change to the product's code.".into())
    } else if let Some(f) = files.iter().max_by_key(|f| f.plus + f.minus) {
        (Some(f.clone()), "The biggest change.".into())
    } else {
        (None, String::new())
    };
    let (key, short, title, tracker, job, url, project) = match task {
        Some(task) => (
            task.external.key.clone(),
            short_key(task),
            task.title.clone(),
            task.external.tracker,
            Job::of(task),
            task.external.url.clone(),
            project_of(task.repo.as_ref().map(ToString::to_string).as_deref()),
        ),
        None => (
            t.task.key.clone(),
            t.task.key.clone(),
            t.task.title.clone(),
            t.task.tracker,
            Job::Change,
            t.task.url.clone(),
            project_of(t.task.repo.as_deref()),
        ),
    };
    Some(Package {
        key,
        tracker,
        short_key: short,
        title,
        job: job.label(),
        mode: run.mode,
        project,
        task_url: url,
        pr_url: pr.url.clone(),
        pr_number: pr.number,
        pr_state: pr.state.clone(),
        host_checks: pr.checks.clone().filter(|c| c != "none"),
        opened: ago(run.finished_at.unwrap_or(run.created_at), now),
        risk,
        risk_why,
        first_look,
        first_look_why,
        files,
        files_note,
        what,
        ronin_risks,
        checks,
        proved,
        agent,
        minutes: minutes(run.duration_ms.unwrap_or(0)),
        told: run.ask.clone().filter(|a| !a.trim().is_empty()),
    })
}

/// Packages waiting for the reviewer first (drafts), oldest first; approved ones after.
pub fn order_packages(packages: &mut [Package]) {
    packages.sort_by_key(|p| (p.pr_state != "draft", std::cmp::Reverse(p.risk == "high"), p.pr_number));
}

// ---- History -----------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HistoryRow {
    pub key: String,
    pub tracker: TrackerKind,
    pub short_key: String,
    pub title: String,
    pub project: Option<String>,
    pub outcome: &'static str,
    /// `good`, `wait`, `bad` or `info`, for the colour.
    pub tone: &'static str,
    pub when: String,
    pub runs: usize,
    pub minutes: u64,
    pub pr_url: Option<String>,
}

/// An outcome in words, and its tone.
pub fn outcome_words(o: Outcome) -> (&'static str, &'static str) {
    match o {
        Outcome::NotStarted => ("Not started", "info"),
        Outcome::Queued => ("Waiting its turn", "info"),
        Outcome::Running => ("Working", "info"),
        Outcome::Blocked => ("Needs a person", "bad"),
        Outcome::Failed => ("Didn't finish", "bad"),
        Outcome::Cancelled => ("Stopped", "info"),
        Outcome::Reported => ("Answered", "good"),
        Outcome::Delivered => ("Change pushed", "good"),
        Outcome::PrOpen => ("With the reviewer", "wait"),
        Outcome::Merged => ("Merged", "good"),
        Outcome::PrClosed => ("Closed without merging", "info"),
    }
}

fn short_key_of(tracker: TrackerKind, key: &str) -> String {
    match key.rsplit_once('#') {
        Some((_, n)) if tracker == TrackerKind::GitHub => format!("#{n}"),
        _ => key.to_string(),
    }
}

pub fn history_rows(rows: &[TaskHistory], now: DateTime<Utc>) -> Vec<HistoryRow> {
    rows.iter()
        .map(|r| {
            let (outcome, tone) = outcome_words(r.outcome);
            HistoryRow {
                key: r.task.key.clone(),
                tracker: r.task.tracker,
                short_key: short_key_of(r.task.tracker, &r.task.key),
                title: r.task.title.clone(),
                project: project_of(r.task.repo.as_deref()),
                outcome,
                tone,
                when: r.last_activity.map(|at| ago(at, now)).unwrap_or_default(),
                runs: r.runs,
                minutes: minutes(r.working_ms),
                pr_url: r.pr.as_ref().map(|p| p.url.clone()),
            }
        })
        .collect()
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EventRow {
    pub day: String,
    pub at: String,
    pub text: String,
    pub detail: String,
    pub status: EventStatus,
    /// `changes`, `checks`, `people`, `agent` or `other`: the filter pills.
    pub group: &'static str,
    pub technical: bool,
    pub link: Option<String>,
    /// `Fix a bug, run 2`.
    pub run: String,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RunRow {
    pub label: String,
    pub state: RunState,
    pub when: String,
    pub minutes: u64,
    pub told: Option<String>,
    pub pr_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TimelineView {
    pub key: String,
    pub tracker: TrackerKind,
    pub short_key: String,
    pub title: String,
    pub url: Option<String>,
    pub project: Option<String>,
    pub outcome: &'static str,
    pub tone: &'static str,
    pub minutes: u64,
    pub runs: Vec<RunRow>,
    pub events: Vec<EventRow>,
    /// The coding agent's name when one worked on the task (`Copilot`), for "What … did".
    pub agent: Option<String>,
    /// The whole timeline as text, for "Copy as text".
    pub text: String,
}

fn mode_words(mode: ModeKind) -> &'static str {
    match mode {
        ModeKind::BugFix => "Fix a bug",
        ModeKind::Development => "Make a change",
        ModeKind::Tester => "Add checks",
        ModeKind::Docs => "Write docs",
        ModeKind::Triage => "Answer a question",
        ModeKind::Analysis => "Look into it",
        ModeKind::Review => "Review a PR",
        ModeKind::StatusReporter => "Status report",
    }
}

fn group(e: &TimelineEvent) -> &'static str {
    match e.kind {
        EventKind::File | EventKind::Commit | EventKind::Push | EventKind::PullRequest | EventKind::PrUpdate => {
            "changes"
        }
        EventKind::Command => "checks",
        EventKind::Approval | EventKind::Draft | EventKind::Escalation => "people",
        EventKind::Agent | EventKind::Refusal if e.phase != Phase::Human => "agent",
        EventKind::Step if e.title.starts_with("Coding agent") => "agent",
        _ if e.phase == Phase::Human => "people",
        _ => "other",
    }
}

/// A coding agent's engine name (`claude_code`, `copilot`) as people say it.
pub fn agent_name(engine: &str) -> String {
    match engine {
        "" => "The coding agent".into(),
        "claude_code" | "claude" => "Claude Code".into(),
        "copilot" => "Copilot".into(),
        "codex" => "Codex".into(),
        "gemini" => "Gemini CLI".into(),
        "aider" => "Aider".into(),
        other => {
            let words = other.replace('_', " ");
            let mut c = words.chars();
            c.next()
                .map(|f| f.to_uppercase().chain(c).collect())
                .unwrap_or_default()
        }
    }
}

pub fn timeline_view(t: &TaskTimeline, now: DateTime<Utc>) -> TimelineView {
    let (outcome, tone) = outcome_words(t.outcome);
    let label = |r: &RunSummary| {
        let n = t.runs.iter().filter(|x| x.created_at <= r.created_at).count();
        let preview = if r.dry_run { " (preview)" } else { "" };
        format!("{}, run {n}{preview}", mode_words(r.mode))
    };
    let runs = t
        .runs
        .iter()
        .rev()
        .map(|r| RunRow {
            label: label(r),
            state: r.state,
            when: ago(r.created_at, now),
            minutes: minutes(r.duration_ms.unwrap_or(0)),
            told: r.ask.clone().filter(|a| !a.trim().is_empty()),
            pr_url: r.pr.as_ref().map(|p| p.url.clone()),
        })
        .collect();
    let events = t
        .events
        .iter()
        .map(|e| {
            let l = line(e);
            EventRow {
                day: e.at.with_timezone(&Local).format("%a %-d %b").to_string(),
                at: l.at,
                text: l.text,
                detail: l.detail,
                status: e.status,
                group: group(e),
                technical: technical(e),
                link: e.link.clone().filter(|l| l.starts_with("http")),
                run: t.runs.iter().find(|r| r.id == e.run_id).map(label).unwrap_or_default(),
            }
        })
        .collect();
    let agent = t
        .events
        .iter()
        .find(|e| e.kind == EventKind::Agent)
        .and_then(|e| e.title.split_whitespace().next())
        .map(agent_name);
    TimelineView {
        key: t.task.key.clone(),
        tracker: t.task.tracker,
        short_key: short_key_of(t.task.tracker, &t.task.key),
        title: t.task.title.clone(),
        url: t.task.url.clone(),
        project: project_of(t.task.repo.as_deref()),
        outcome,
        tone,
        minutes: minutes(t.working_ms),
        runs,
        events,
        agent,
        text: ronin_core::timeline_text::render_timeline(t),
    }
}

/// A history row from a whole timeline (the sample tasks have no store to ask).
pub fn history_of(t: &TaskTimeline) -> TaskHistory {
    let mut modes: Vec<ModeKind> = t.runs.iter().map(|r| r.mode).collect();
    modes.sort();
    modes.dedup();
    TaskHistory {
        task: t.task.clone(),
        outcome: t.outcome,
        runs: t.runs.len(),
        modes,
        latest_mode: t.runs.last().map(|r| r.mode),
        latest_state: t.runs.last().map(|r| r.state),
        started_at: t.started_at,
        last_activity: t.events.last().map(|e| e.at).or(t.finished_at).or(t.started_at),
        working_ms: t.working_ms,
        cost: t.cost,
        pr: t.runs.iter().rev().find_map(|r| r.pr.clone()),
        summary: t.runs.last().and_then(|r| r.summary.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sample::Sample;

    #[test]
    fn agents_and_file_counts_read_like_people_say_them() {
        assert_eq!(agent_name("claude_code"), "Claude Code");
        assert_eq!(agent_name("copilot"), "Copilot");
        let done = "Opened draft PR #7 `fix: remove dangling conjunction`: 2 file(s), +12/-0";
        assert_eq!(done.rsplit_once(": ").map(|(_, r)| r), Some("2 file(s), +12/-0"));
    }

    #[test]
    fn summary_sections_split_and_join_lines() {
        let s = "Ask:     Fix #2\nDone:    - Opened draft PR #7 `fix`: 2 file(s), +12/-0\n         - Baseline green\n           (70 passed)\nRisks:   - pytest could not run\nNext:    Review draft PR #7\n\nRONIN_DONE · run_id=x";
        let m = summary_sections(s);
        assert_eq!(m["Ask"], ["Fix #2"]);
        assert_eq!(
            m["Done"],
            [
                "Opened draft PR #7 `fix`: 2 file(s), +12/-0",
                "Baseline green (70 passed)"
            ]
        );
        assert_eq!(m["Risks"], ["pytest could not run"]);
        assert_eq!(m["Next"], ["Review draft PR #7"]);
    }

    #[test]
    fn a_finished_change_is_a_package_with_its_risk_and_first_file() {
        let s = Sample::new();
        let now = Utc::now();
        let (tasks, _, _) = s.snapshot();
        let packages: Vec<Package> = tasks
            .iter()
            .filter_map(|task| package(Some(task), &s.timeline(task, now), now))
            .collect();
        assert_eq!(packages.len(), 1, "the checks task has a draft PR");
        let p = &packages[0];
        assert_eq!(p.short_key, "#3");
        assert_eq!(p.pr_state, "draft");
        assert_eq!(p.risk, "low", "{:?}", p.risk_why);
        assert!(p.first_look.is_some());
        assert!(p.checks.iter().any(|c| c.when == "after" && c.ok));
    }

    #[test]
    fn sensitive_files_and_failing_checks_make_it_high_risk() {
        let s = Sample::new();
        let now = Utc::now();
        let (tasks, _, _) = s.snapshot();
        let task = tasks.iter().find(|t| t.external.key.ends_with("#3")).unwrap();
        let mut t = s.timeline(task, now);
        let run = t.runs.last_mut().unwrap();
        run.files.push(ronin_core::traits::scm::FileChange {
            path: "src/auth/login.py".into(),
            kind: ronin_core::traits::scm::FileChangeKind::Modified,
            insertions: 2,
            deletions: 1,
        });
        let p = package(Some(task), &t, now).unwrap();
        assert_eq!(p.risk, "high");
        assert_eq!(
            p.first_look.as_ref().map(|f| f.path.as_str()),
            Some("src/auth/login.py")
        );
        assert!(p.risk_why[0].contains("auth"), "{:?}", p.risk_why);
    }

    #[test]
    fn the_task_screen_follows_the_run_through_the_six_steps() {
        let mut s = Sample::new();
        let now = Utc::now();
        let key = "PAY-41";
        let task = s.snapshot().0.into_iter().find(|t| t.external.key == key).unwrap();
        let v = task_view(&task, &s.timeline(&task, now), now);
        assert_eq!(v.state, "not_started");
        s.start(key);
        let v = task_view(&task, &s.timeline(&task, now), now);
        assert_eq!(v.state, "working");
        assert_eq!(v.steps[0].status, "now");
        assert!(!v.steps[0].lines.is_empty(), "reading the task shows what it did");
        assert!(v.approach.contains("draft"));

        let done = s
            .snapshot()
            .0
            .into_iter()
            .find(|t| t.external.key.ends_with("#3"))
            .unwrap();
        let v = task_view(&done, &s.timeline(&done, now), now);
        assert_eq!(v.state, "waiting");
        assert!(v.steps[..5].iter().all(|st| st.status == "done"));
        assert!(v.pr_url.is_some());
    }

    #[test]
    fn history_groups_events_for_the_filter_pills() {
        let s = Sample::new();
        let now = Utc::now();
        let task = s
            .snapshot()
            .0
            .into_iter()
            .find(|t| t.external.key.ends_with("#3"))
            .unwrap();
        let v = timeline_view(&s.timeline(&task, now), now);
        assert_eq!(v.outcome, "With the reviewer");
        assert_eq!(v.agent.as_deref(), Some("Copilot"));
        for g in ["changes", "checks", "agent"] {
            assert!(v.events.iter().any(|e| e.group == g), "{g}");
        }
        assert!(v.text.contains(&task.external.key));
        let rows = history_rows(&[history_of(&s.timeline(&task, now))], now);
        assert_eq!(rows[0].short_key, "#3");
        assert_eq!(rows[0].tone, "wait");
    }
}

#[cfg(test)]
mod fixtures {
    use super::*;
    use crate::sample::Sample;

    /// Every screen's data from the samples, for the window's browser harness. Run with
    /// `cargo test dump_screens -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn dump_screens() {
        let mut s = Sample::new();
        let now = Utc::now();
        s.start("PAY-41");
        s.start("acme/supplier-onboarding-service#4");
        let (tasks, runs, drafts) = s.snapshot();
        let task = |k: &str| tasks.iter().find(|t| t.external.key == k).unwrap();
        let mut packages: Vec<Package> = tasks
            .iter()
            .filter_map(|t| package(Some(t), &s.timeline(t, now), now))
            .collect();
        order_packages(&mut packages);
        let found = crate::connections::sample_found();
        let out = serde_json::json!({
            "today": {
                "status": "sample", "note": "Sample tasks (RONIN_DESKTOP_SAMPLE is set). Nothing here reaches GitHub.",
                "fetching": false, "greeting": "Good morning, Asha.", "date": "Sunday, 6 December", "role": "operator",
                "today": crate::today::build(&tasks, &runs, &drafts, &[], None, now),
            },
            "task_working": task_view(task("PAY-41"), &s.timeline(task("PAY-41"), now), now),
            "task_waiting": task_view(task("acme/supplier-onboarding-service#3"), &s.timeline(task("acme/supplier-onboarding-service#3"), now), now),
            "task_new": task_view(task("OPS-7"), &s.timeline(task("OPS-7"), now), now),
            "review": { "status": "sample", "note": null, "me": "ravi", "waiting": packages, "approved": [] },
            "history": history_rows(&s.history(now), now),
            "timeline": timeline_view(&s.timeline(task("acme/supplier-onboarding-service#3"), now), now),
            "settings": {
                "status": "sample", "me": "asha", "role": "operator",
                "connections": crate::connections::connections(&crate::connections::sample_status(), &found),
                "why": "Sample settings: Ronin isn't running, so nothing here changes.",
            },
            "setup": crate::connections::setup_view(&found),
        });
        println!("FIXTURES={out}");
    }
}
