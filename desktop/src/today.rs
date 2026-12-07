//! The Today screen, worked out from what Ronin stores: tasks, their runs and pending drafts.
//!
//! Everything the operator reads is in plain words here, so the window only lays it out. The
//! job (Ronin's mode) is picked from the task itself; the operator never chooses one.

use std::collections::HashMap;

use chrono::{DateTime, Local, Utc};
use ronin_core::draft::{ChannelKind, Draft, DraftStatus, DraftTarget};
use ronin_core::ids::TaskId;
use ronin_core::mode::ModeKind;
use ronin_core::run::{Run, RunState};
use ronin_core::task::{Task, TaskStatus, TrackerKind};
use serde::Serialize;

use crate::schedule::{self, Planned};

/// What kind of job a task is, in the operator's words (shared with Ronin's Autopilot).
pub use ronin_core::job::Job;

/// The six steps every task goes through, the same words on every screen.
pub const STEPS: [&str; 6] = [
    "Read the task",
    "Make a plan",
    "Make the change",
    "Run the checks",
    "Package for review",
    "Reviewer decides",
];

/// Where a run is among [`STEPS`], or `None` when it isn't doing anything.
pub fn step_of(state: RunState) -> Option<usize> {
    match state {
        RunState::Preparing => Some(0),
        RunState::Planning => Some(1),
        RunState::Executing => Some(2),
        RunState::Verifying => Some(3),
        RunState::Packaging | RunState::Reporting => Some(4),
        _ => None,
    }
}

/// The first sentence or line of a description, without Markdown marks, at most 160 characters.
pub fn plain(description: &str) -> String {
    let line = description
        .lines()
        .map(|l| l.trim().trim_start_matches(['#', '-', '*', '>', ' ']).trim())
        .find(|l| !l.is_empty() && !l.starts_with("```"))
        .unwrap_or_default();
    let cleaned: String = line.chars().filter(|c| !matches!(c, '*' | '`')).collect();
    let sentence = match cleaned.find(". ") {
        Some(i) => &cleaned[..=i],
        None => cleaned.as_str(),
    };
    if sentence.chars().count() <= 160 {
        sentence.to_string()
    } else {
        let cut: String = sentence.chars().take(157).collect();
        format!("{}…", cut.trim_end())
    }
}

pub fn tracker_label(tracker: TrackerKind) -> &'static str {
    match tracker {
        TrackerKind::GitHub => "GitHub",
        TrackerKind::Jira => "Jira",
        TrackerKind::AzureDevOps => "Azure Boards",
        TrackerKind::Linear => "Linear",
    }
}

/// `#12` for a GitHub issue (`owner/name#12`), the tracker's key otherwise.
pub fn short_key(task: &Task) -> String {
    match task.external.key.rsplit_once('#') {
        Some((_, n)) if task.external.tracker == TrackerKind::GitHub => format!("#{n}"),
        _ => task.external.key.clone(),
    }
}

/// `supplier-onboarding-service` becomes `Supplier onboarding service`.
pub fn project_name(repo_name: &str) -> String {
    let words = repo_name.replace(['-', '_'], " ");
    let mut chars = words.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Card {
    pub key: String,
    pub short_key: String,
    pub tracker: TrackerKind,
    pub source: &'static str,
    pub title: String,
    pub plain: String,
    pub job: &'static str,
    pub mode: ModeKind,
    pub project: Option<String>,
    /// `ready`, `queued` or `scheduled`.
    pub state: &'static str,
    /// When it is planned to start, as a person says it: `14:30`, `tomorrow 09:00`.
    pub at: Option<String>,
    /// The planned run in Ronin's queue (to change its time or drop the plan). `None` for a
    /// sample plan.
    pub run_id: Option<String>,
    pub url: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Working {
    pub run_id: String,
    pub key: String,
    pub tracker: TrackerKind,
    pub short_key: String,
    pub title: String,
    pub step: usize,
    pub step_label: &'static str,
    pub minutes: i64,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase", rename_all_fields = "camelCase", tag = "kind")]
pub enum NeedsYou {
    /// Ronin wrote something to post; the operator's click approves this exact text.
    Reply {
        draft_id: String,
        short_key: String,
        title: String,
        body: String,
        place: String,
    },
    /// A run stopped and needs a person.
    Stuck {
        run_id: String,
        key: String,
        tracker: TrackerKind,
        mode: ModeKind,
        short_key: String,
        title: String,
        why: String,
        retry: bool,
    },
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Waiting {
    pub key: String,
    pub tracker: TrackerKind,
    pub short_key: String,
    pub title: String,
    pub since: String,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Today {
    pub needs_you: Vec<NeedsYou>,
    pub working: Vec<Working>,
    pub tasks: Vec<Card>,
    pub waiting: Vec<Waiting>,
    pub projects: usize,
}

/// Where a draft will be posted, as a person would say it.
pub fn place_of(target: &DraftTarget) -> String {
    let a = &target.address;
    match target.channel {
        ChannelKind::PrComment => format!("GitHub ({a})"),
        ChannelKind::JiraComment => format!("Jira ({a})"),
        ChannelKind::Slack => format!("Slack ({a})"),
        ChannelKind::Teams => format!("Teams ({a})"),
        ChannelKind::Email => format!("an email to {a}"),
    }
}

pub fn local_time(at: DateTime<Utc>) -> String {
    at.with_timezone(&Local).format("%H:%M").to_string()
}

pub fn ago(at: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let mins = (now - at).num_minutes().max(0);
    match mins {
        0 => "just now".into(),
        1..=59 => format!("{mins} min ago"),
        60..=1439 => format!("{} h ago", mins / 60),
        _ => format!("on {}", at.with_timezone(&Local).format("%a %-d %b")),
    }
}

pub fn why_stuck(state: RunState) -> String {
    match state {
        RunState::Blocked => {
            "Ronin stopped safely and saved its work. It needs someone to look before it can go on.".into()
        }
        RunState::Paused => "This task is paused. Press Try again to carry on from where it stopped.".into(),
        _ => "Ronin couldn't finish this one and changed nothing that matters. Try again, or ask your reviewer.".into(),
    }
}

/// Builds the screen. `me` keeps only tasks assigned to that name (case ignored).
pub fn build(
    tasks: &[Task],
    runs: &[Run],
    drafts: &[Draft],
    planned: &[Planned],
    me: Option<&str>,
    now: DateTime<Utc>,
) -> Today {
    // Dry runs are previews from the CLI and never change what the operator sees. `latest` is
    // each task's newest real run; `latest_code` its newest run that can open a draft PR.
    let opens_pr = |r: &Run| {
        r.mode
            .capabilities()
            .contains(&ronin_core::mode::Capability::OpenDraftPr)
    };
    let mut latest: HashMap<TaskId, &Run> = HashMap::new();
    let mut latest_code: HashMap<TaskId, &Run> = HashMap::new();
    for run in runs.iter().filter(|r| !r.dry_run) {
        let slot = latest.entry(run.task_id).or_insert(run);
        if run.created_at > slot.created_at {
            *slot = run;
        }
        if opens_pr(run) {
            let slot = latest_code.entry(run.task_id).or_insert(run);
            if run.created_at > slot.created_at {
                *slot = run;
            }
        }
    }
    let by_id: HashMap<TaskId, &Task> = tasks.iter().map(|t| (t.id, t)).collect();

    let mut today = Today {
        needs_you: Vec::new(),
        working: Vec::new(),
        tasks: Vec::new(),
        waiting: Vec::new(),
        projects: 0,
    };

    for draft in drafts.iter().filter(|d| d.status == DraftStatus::Pending) {
        let task = draft.task_id.and_then(|id| by_id.get(&id));
        today.needs_you.push(NeedsYou::Reply {
            draft_id: draft.id.to_string(),
            short_key: task.map(|t| short_key(t)).unwrap_or_default(),
            title: task
                .map(|t| t.title.clone())
                .or_else(|| draft.subject.clone())
                .unwrap_or_else(|| "A message from Ronin".into()),
            body: draft.body.clone(),
            place: place_of(&draft.target),
        });
    }

    let mine = |t: &&Task| match me {
        Some(me) => t.assignee.as_deref().is_some_and(|a| a.eq_ignore_ascii_case(me)),
        None => true,
    };
    let mut projects = std::collections::BTreeSet::new();
    let mut ordered: Vec<&Task> = tasks.iter().filter(mine).collect();
    ordered.sort_by_key(|t| std::cmp::Reverse(t.updated_at));

    for task in ordered {
        let run = latest.get(&task.id).copied();
        let plan = planned
            .iter()
            .find(|p| p.key == task.external.key && p.tracker == task.external.tracker);
        if let Some(run) = run {
            if run.state.is_active() {
                let step = step_of(run.state).unwrap_or(0);
                today.working.push(Working {
                    run_id: run.id.to_string(),
                    key: task.external.key.clone(),
                    tracker: task.external.tracker,
                    short_key: short_key(task),
                    title: task.title.clone(),
                    step,
                    step_label: STEPS[step],
                    minutes: run.started_at.map(|s| (now - s).num_minutes().max(0)).unwrap_or(0),
                });
                continue;
            }
            if matches!(run.state, RunState::Blocked | RunState::Paused | RunState::Failed) {
                today.needs_you.push(NeedsYou::Stuck {
                    run_id: run.id.to_string(),
                    key: task.external.key.clone(),
                    tracker: task.external.tracker,
                    mode: run.mode,
                    short_key: short_key(task),
                    title: task.title.clone(),
                    why: why_stuck(run.state),
                    retry: run.state != RunState::Failed,
                });
                continue;
            }
            // A finished change waits for the reviewer, even if a read-only run (a review, a triage
            // reply) came after it.
            if let Some(code) = latest_code.get(&task.id).filter(|c| c.state == RunState::Completed) {
                today.waiting.push(Waiting {
                    key: task.external.key.clone(),
                    tracker: task.external.tracker,
                    short_key: short_key(task),
                    title: task.title.clone(),
                    since: ago(code.finished_at.unwrap_or(code.updated_at), now),
                });
                continue;
            }
            // A question Ronin answered is done; its reply shows above until it's posted.
            if run.state == RunState::Completed && Job::of(task) == Job::Answer {
                continue;
            }
        }
        if task.status.is_terminal() || task.status == TaskStatus::InReview {
            continue;
        }
        let job = Job::of(task);
        let project = task.repo.as_ref().map(|r| project_name(&r.name));
        if let Some(p) = &project {
            projects.insert(p.clone());
        }
        let queued = run.is_some_and(|r| r.state == RunState::Queued && r.is_due(now));
        // Planned for later: a run waiting in Ronin's queue for its time, or a sample plan.
        let later = run.filter(|r| r.state == RunState::Queued && !r.is_due(now));
        let starts = later
            .and_then(|r| r.start_at)
            .or(plan.filter(|_| !queued).map(|p| p.at));
        today.tasks.push(Card {
            key: task.external.key.clone(),
            short_key: short_key(task),
            tracker: task.external.tracker,
            source: tracker_label(task.external.tracker),
            title: task.title.clone(),
            plain: plain(&task.description),
            job: job.label(),
            mode: job.mode(),
            project,
            state: if queued {
                "queued"
            } else if starts.is_some() {
                "scheduled"
            } else {
                "ready"
            },
            at: starts.map(|at| schedule::when(at, now.with_timezone(&Local))),
            run_id: later.map(|r| r.id.to_string()),
            url: task.external.url.clone(),
        });
    }
    today.projects = projects.len();
    today
}

#[cfg(test)]
mod tests {
    use super::*;
    use ronin_core::budget::Budget;
    use ronin_core::task::{ExternalRef, TaskKind};

    fn task(key: &str, title: &str) -> Task {
        let mut t = Task::new(ExternalRef::new(TrackerKind::GitHub, key), title);
        t.repo = Some("github:acme/supplier-onboarding".parse().unwrap());
        t
    }

    #[test]
    fn the_job_comes_from_the_task() {
        let mut t = task("acme/a#1", "Names ending in & Co don't match");
        t.kind = TaskKind::Bug;
        assert_eq!(Job::of(&t), Job::FixBug);
        t.labels = vec!["docs".into()];
        assert_eq!(Job::of(&t), Job::WriteDocs);
        let q = task("acme/a#2", "When does review happen?");
        assert_eq!(Job::of(&q).mode(), ModeKind::Triage);
        let c = task("acme/a#3", "Show the invoice number");
        assert_eq!(Job::of(&c), Job::Change);
    }

    #[test]
    fn plain_takes_the_first_sentence_without_markdown() {
        assert_eq!(plain("## Bug\n\n**Smith & Co** should match. More detail here."), "Bug");
        assert_eq!(
            plain("`normalize_name` keeps the and. It should not."),
            "normalize_name keeps the and."
        );
        assert!(plain(&"word ".repeat(80)).ends_with('…'));
        assert_eq!(plain(""), "");
    }

    #[test]
    fn keys_and_projects_read_like_people_say_them() {
        assert_eq!(short_key(&task("acme/a#12", "t")), "#12");
        let mut j = task("PAY-41", "t");
        j.external.tracker = TrackerKind::Jira;
        assert_eq!(short_key(&j), "PAY-41");
        assert_eq!(
            project_name("supplier-onboarding_service"),
            "Supplier onboarding service"
        );
    }

    #[test]
    fn runs_and_drafts_put_each_task_in_one_place() {
        let now = Utc::now();
        let ready = task("acme/a#1", "Ready one");
        let busy = task("acme/a#2", "Busy one");
        let stuck = task("acme/a#3", "Stuck one");
        let done = task("acme/a#4", "Done one");
        let planned = task("acme/a#5", "Later one");
        let queued_later = task("acme/a#6", "Queued for later");
        let mut r_later = Run::new(&queued_later, ModeKind::BugFix, Budget::default())
            .with_start_at(Some(now + chrono::Duration::hours(3)));
        r_later.created_at = now;
        let mut r_busy = Run::new(&busy, ModeKind::BugFix, Budget::default());
        r_busy.state = RunState::Executing;
        let mut r_stuck = Run::new(&stuck, ModeKind::BugFix, Budget::default());
        r_stuck.state = RunState::Blocked;
        let mut r_done = Run::new(&done, ModeKind::BugFix, Budget::default());
        r_done.state = RunState::Completed;
        let mut draft = Draft::new(
            DraftTarget::new(ChannelKind::PrComment, "acme/a#1"),
            None,
            "Here is the answer.",
        );
        draft.task_id = Some(ready.id);
        let plan = Planned {
            key: planned.external.key.clone(),
            tracker: TrackerKind::GitHub,
            title: planned.title.clone(),
            mode: ModeKind::Development,
            at: now,
        };
        let later_id = r_later.id.to_string();
        let today = build(
            &[ready, busy, stuck, done, planned, queued_later],
            &[r_busy, r_stuck, r_done, r_later],
            &[draft],
            &[plan],
            None,
            now,
        );
        assert_eq!(today.working.len(), 1);
        assert_eq!(today.working[0].step_label, "Make the change");
        assert_eq!(today.waiting.len(), 1);
        assert_eq!(today.needs_you.len(), 2, "one reply and one stuck run");
        let mut states: Vec<_> = today.tasks.iter().map(|c| (c.short_key.as_str(), c.state)).collect();
        states.sort();
        assert_eq!(states, vec![("#1", "ready"), ("#5", "scheduled"), ("#6", "scheduled")]);
        let later = today.tasks.iter().find(|c| c.short_key == "#6").unwrap();
        assert_eq!(
            later.run_id.as_deref(),
            Some(later_id.as_str()),
            "its run, to change the time"
        );
        assert!(later.at.is_some());
        assert_eq!(today.projects, 1);
    }

    #[test]
    fn dry_runs_and_read_only_runs_dont_hide_a_task() {
        let now = Utc::now();
        let previewed = task("acme/a#1", "Previewed only");
        let reviewed = task("acme/a#2", "Changed, then reviewed");
        let mut dry = Run::new(&previewed, ModeKind::Docs, Budget::default());
        dry.dry_run = true;
        dry.state = RunState::Blocked;
        let mut change = Run::new(&reviewed, ModeKind::BugFix, Budget::default());
        change.state = RunState::Completed;
        let mut review = Run::new(&reviewed, ModeKind::Review, Budget::default());
        review.state = RunState::Completed;
        review.created_at = change.created_at + chrono::Duration::minutes(5);
        let today = build(&[previewed, reviewed], &[dry, change, review], &[], &[], None, now);
        assert!(
            today.needs_you.is_empty(),
            "a blocked dry run isn't the operator's problem"
        );
        assert_eq!(today.tasks.len(), 1);
        assert_eq!(today.tasks[0].title, "Previewed only");
        assert_eq!(today.waiting.len(), 1);
        assert_eq!(today.waiting[0].title, "Changed, then reviewed");
    }

    #[test]
    fn me_keeps_only_my_tasks() {
        let mut mine = task("acme/a#1", "Mine");
        mine.assignee = Some("Asha".into());
        let theirs = task("acme/a#2", "Theirs");
        let today = build(&[mine, theirs], &[], &[], &[], Some("asha"), Utc::now());
        assert_eq!(today.tasks.len(), 1);
        assert_eq!(today.tasks[0].title, "Mine");
    }
}
