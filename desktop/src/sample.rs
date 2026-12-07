//! Sample tasks, shown when Ronin isn't installed or set up yet (or with `RONIN_DESKTOP_SAMPLE=1`).
//!
//! They go through the same Today logic as real ones. Starting a sample task moves it through
//! the six steps on a timer, one task at a time; nothing leaves this computer.

use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use ronin_core::budget::{Budget, Usd};
use ronin_core::draft::{ChannelKind, Draft, DraftTarget};
use ronin_core::mode::ModeKind;
use ronin_core::run::{Run, RunState};
use ronin_core::task::{ExternalRef, Task, TaskKind, TrackerKind};
use ronin_core::timeline::{
    self, EventKind, EventStatus, Phase, PrInfo, TaskHistory, TaskRef, TaskTimeline, TimelineEvent,
};
use ronin_core::traits::scm::{FileChange, FileChangeKind};

use crate::today::Job;

/// How long a sample task spends on each step.
const STEP: Duration = Duration::from_secs(6);
const ACTIVE: [RunState; 5] = [
    RunState::Preparing,
    RunState::Planning,
    RunState::Executing,
    RunState::Verifying,
    RunState::Packaging,
];

pub struct Sample {
    tasks: Vec<Task>,
    done: Vec<Run>,
    draft: Option<Draft>,
    /// Task key, when it was started, and what the operator told Ronin with it.
    started: Vec<(String, Instant, Option<String>)>,
    /// PR URLs the reviewer approved.
    approved: Vec<String>,
}

fn task(
    tracker: TrackerKind,
    key: &str,
    repo: Option<&str>,
    kind: TaskKind,
    labels: &[&str],
    title: &str,
    description: &str,
) -> Task {
    let mut t = Task::new(ExternalRef::new(tracker, key), title);
    t.kind = kind;
    t.labels = labels.iter().map(|l| l.to_string()).collect();
    t.description = description.into();
    t.repo = repo.and_then(|r| r.parse().ok());
    t
}

impl Default for Sample {
    fn default() -> Self {
        Self::new()
    }
}

impl Sample {
    pub fn new() -> Self {
        let sup = Some("github:acme/supplier-onboarding-service");
        let gh = TrackerKind::GitHub;
        let tasks = vec![
            task(
                gh,
                "acme/supplier-onboarding-service#2",
                sup,
                TaskKind::Bug,
                &["bug"],
                "Company names ending in “& Co” are not matched",
                "“Smith & Co” should match the supplier “Smith”, but it doesn’t today.",
            ),
            task(
                TrackerKind::Jira,
                "PAY-41",
                Some("github:acme/payments-api"),
                TaskKind::Story,
                &[],
                "Show the invoice number in the receipt email",
                "Customers ask which invoice a receipt is for. Add the number to the email.",
            ),
            task(
                gh,
                "acme/supplier-onboarding-service#4",
                sup,
                TaskKind::Story,
                &[],
                "Treat “P.O. Box” the same as “PO Box”",
                "Two ways of writing the same address should count as one.",
            ),
            task(
                TrackerKind::AzureDevOps,
                "OPS-7",
                Some("github:acme/reporting-service"),
                TaskKind::Bug,
                &[],
                "Nightly export stops when one row is bad",
                "One broken row should be skipped and reported, not stop the whole export.",
            ),
            task(
                gh,
                "acme/supplier-onboarding-service#5",
                sup,
                TaskKind::Task,
                &["docs"],
                "Explain how scanned digits are repaired",
                "Describe how letters misread as digits (O as 0) are fixed.",
            ),
            task(
                gh,
                "acme/supplier-onboarding-service#1",
                sup,
                TaskKind::Task,
                &["question"],
                "When does the pipeline send a supplier to human review?",
                "",
            ),
            task(
                gh,
                "acme/supplier-onboarding-service#3",
                sup,
                TaskKind::Task,
                &["tests"],
                "Add automatic checks for the space-fixing step",
                "",
            ),
        ];
        let finished = |t: &Task, mode: ModeKind, mins: i64| {
            let mut r = Run::new(t, mode, Budget::default());
            r.state = RunState::Completed;
            let finished = Utc::now() - chrono::Duration::minutes(mins);
            r.created_at = finished - chrono::Duration::minutes(4);
            r.started_at = Some(r.created_at);
            r.finished_at = Some(finished);
            r
        };
        let done = vec![
            finished(&tasks[5], ModeKind::Triage, 30),
            finished(&tasks[6], ModeKind::Tester, 22),
        ];
        let mut draft = Draft::new(
            DraftTarget::new(ChannelKind::PrComment, "acme/supplier-onboarding-service#1"),
            None,
            "A supplier goes to human review when the tax ID check fails, when the name match is below 85%, or when the address is a P.O. Box. The rules are in docs/design.md, section 4.",
        );
        draft.task_id = Some(tasks[5].id);
        Self {
            tasks,
            done,
            draft: Some(draft),
            started: Vec::new(),
            approved: Vec::new(),
        }
    }

    #[cfg(test)]
    pub fn start(&mut self, key: &str) {
        self.start_with(key, None);
    }

    /// Starts (or starts again) a task; `ask` is what the operator or reviewer told Ronin.
    pub fn start_with(&mut self, key: &str, ask: Option<String>) {
        if !self.tasks.iter().any(|t| t.external.key == key) {
            return;
        }
        if ask.is_some() {
            self.started.retain(|(k, _, _)| k != key);
        } else if self.started.iter().any(|(k, _, _)| k == key) {
            return;
        }
        self.started.push((key.to_string(), Instant::now(), ask));
    }

    /// Stop: the task goes back to the list.
    pub fn cancel(&mut self, key: &str) {
        self.started.retain(|(k, _, _)| k != key);
    }

    pub fn approve(&mut self, pr_url: &str) {
        if !self.approved.iter().any(|u| u == pr_url) {
            self.approved.push(pr_url.to_string());
        }
    }

    pub fn post(&mut self, draft_id: &str) {
        if self.draft.as_ref().is_some_and(|d| d.id.to_string() == draft_id) {
            self.draft = None;
        }
    }

    /// Tasks, runs and drafts as they are right now.
    pub fn snapshot(&self) -> (Vec<Task>, Vec<Run>, Vec<Draft>) {
        let now = Instant::now();
        let mut runs = self.done.clone();
        let mut free_at: Option<Instant> = None;
        for (key, asked, ask) in &self.started {
            let Some(task) = self.tasks.iter().find(|t| &t.external.key == key) else {
                continue;
            };
            let begin = free_at.map_or(*asked, |f| f.max(*asked));
            let mut run = Run::new(task, Job::of(task).mode(), Budget::default());
            run.ask.clone_from(ask);
            if now < begin {
                run.state = RunState::Queued;
            } else {
                let elapsed = now - begin;
                let step = (elapsed.as_secs() / STEP.as_secs()) as usize;
                run.started_at = chrono::Duration::from_std(elapsed).ok().map(|d| Utc::now() - d);
                run.state = ACTIVE.get(step).copied().unwrap_or(RunState::Completed);
                if run.state == RunState::Completed {
                    run.finished_at = Some(Utc::now());
                }
            }
            free_at = Some(begin + STEP * ACTIVE.len() as u32);
            runs.push(run);
        }
        (self.tasks.clone(), runs, self.draft.iter().cloned().collect())
    }

    pub fn task(&self, key: &str) -> Option<&Task> {
        self.tasks.iter().find(|t| t.external.key == key)
    }

    /// The task's timeline as Ronin would record it, from the runs in [`Self::snapshot`].
    pub fn timeline(&self, task: &Task, now: DateTime<Utc>) -> TaskTimeline {
        let (_, runs, _) = self.snapshot();
        let mut runs: Vec<Run> = runs.into_iter().filter(|r| r.task_id == task.id).collect();
        runs.sort_by_key(|r| r.created_at);
        let mut events = Vec::new();
        let mut summaries = Vec::new();
        for (i, run) in runs.iter().enumerate() {
            let (run_events, pr, files, summary) = self.script(task, run, i, now);
            let mut s = timeline::summarize(run, &run_events, &[]);
            s.pr = pr;
            s.files = files;
            s.summary = summary;
            s.duration_ms = run
                .started_at
                .map(|st| (run.finished_at.unwrap_or(now) - st).num_milliseconds().max(0) as u64);
            events.extend(run_events);
            summaries.push(s);
        }
        events.sort_by_key(|e| e.at);
        TaskTimeline {
            task: TaskRef::from(task),
            outcome: timeline::outcome(&summaries),
            started_at: runs.first().map(|r| r.created_at),
            finished_at: runs.iter().filter_map(|r| r.finished_at).max(),
            elapsed_ms: None,
            working_ms: summaries.iter().filter_map(|r| r.duration_ms).sum(),
            cost: Usd::default(),
            runs: summaries,
            events,
        }
    }

    /// Every sample task Ronin has touched, newest first.
    pub fn history(&self, now: DateTime<Utc>) -> Vec<TaskHistory> {
        let mut rows: Vec<TaskHistory> = self
            .tasks
            .iter()
            .map(|t| self.timeline(t, now))
            .filter(|t| !t.runs.is_empty())
            .map(|t| crate::screens::history_of(&t))
            .collect();
        rows.sort_by_key(|r| std::cmp::Reverse(r.last_activity));
        rows
    }

    /// What one run did, step by step, as far as it has got.
    #[allow(clippy::type_complexity)]
    fn script(
        &self,
        task: &Task,
        run: &Run,
        index: usize,
        now: DateTime<Utc>,
    ) -> (Vec<TimelineEvent>, Option<PrInfo>, Vec<FileChange>, Option<String>) {
        let job = Job::of(task);
        let reached = match run.state {
            RunState::Queued => None,
            RunState::Completed => Some(5),
            s => crate::today::step_of(s),
        };
        let start = run.started_at.unwrap_or(run.created_at);
        let step = chrono::Duration::from_std(STEP).unwrap_or_default();
        let mut out = Vec::new();
        let mut ev = |n: i32, phase: Phase, kind: EventKind, status: EventStatus, title: &str, detail: &str| {
            out.push(TimelineEvent {
                at: start + step * n + chrono::Duration::seconds(i64::from(n)),
                ended_at: None,
                duration_ms: None,
                run_id: run.id,
                mode: run.mode,
                phase,
                kind,
                status,
                title: title.into(),
                detail: detail.into(),
                link: None,
                actor: "ronin".into(),
            });
        };
        ev(
            0,
            Phase::Queue,
            EventKind::State,
            EventStatus::Info,
            &format!("Queued a {} run", run.mode),
            "",
        );
        let Some(reached) = reached else {
            return (out, None, Vec::new(), None);
        };
        let check = "python -m pytest -q";
        ev(
            0,
            Phase::Prepare,
            EventKind::Step,
            EventStatus::Ok,
            "Ran the project's checks on the untouched branch",
            "",
        );
        ev(
            0,
            Phase::Prepare,
            EventKind::Command,
            EventStatus::Ok,
            &format!("Ran `{check}`"),
            "passed",
        );
        if reached >= 1 {
            ev(
                1,
                Phase::Plan,
                EventKind::Step,
                EventStatus::Ok,
                "Chose the files to read",
                "",
            );
            ev(
                1,
                Phase::Plan,
                EventKind::Step,
                EventStatus::Ok,
                "Planned the change",
                "",
            );
        }
        if reached >= 2 {
            if job == Job::FixBug {
                ev(
                    2,
                    Phase::Reproduce,
                    EventKind::Step,
                    EventStatus::Ok,
                    "Coding agent wrote the regression test (attempt 1)",
                    "",
                );
                ev(
                    2,
                    Phase::Reproduce,
                    EventKind::Artifact,
                    EventStatus::Info,
                    "Proved the bug: the regression test fails before the fix",
                    "reproduction.txt",
                );
            }
            if job == Job::Answer {
                ev(
                    2,
                    Phase::Analyse,
                    EventKind::Step,
                    EventStatus::Ok,
                    "Read the code that decides it",
                    "",
                );
            } else {
                ev(
                    2,
                    Phase::Implement,
                    EventKind::Step,
                    EventStatus::Ok,
                    "Coding agent made the change (attempt 1)",
                    "",
                );
                ev(
                    2,
                    Phase::Implement,
                    EventKind::Agent,
                    EventStatus::Ok,
                    "copilot finished: success",
                    "3 turn(s), $0.0000, copilot",
                );
            }
        }
        if reached >= 3 && job != Job::Answer {
            ev(
                3,
                Phase::Test,
                EventKind::Command,
                EventStatus::Ok,
                &format!("Ran `{check}`"),
                "passed",
            );
            ev(
                3,
                Phase::Test,
                EventKind::Artifact,
                EventStatus::Info,
                "Recorded the verification results",
                "verification.txt",
            );
        }
        let repo = task.repo.as_ref().map_or("acme/project".to_string(), |r| r.slug());
        let number = 8 + index as u64 + self.tasks.iter().position(|t| t.id == task.id).unwrap_or(0) as u64 * 3;
        let url = format!("https://github.com/{repo}/pull/{number}");
        let mut pr = None;
        let mut files = Vec::new();
        if reached >= 4 && job != Job::Answer {
            let branch = format!("ronin/{}/{}", run.mode, number);
            ev(
                4,
                Phase::Deliver,
                EventKind::Commit,
                EventStatus::Ok,
                &format!("Committed \"{}\"", task.title),
                &format!("on {branch}, 1 file(s)"),
            );
            ev(
                4,
                Phase::Deliver,
                EventKind::Push,
                EventStatus::Ok,
                &format!("Pushed `{branch}`"),
                "",
            );
            ev(
                4,
                Phase::Deliver,
                EventKind::PullRequest,
                EventStatus::Ok,
                &format!("Opened draft PR #{number}"),
                "",
            );
            let (path, kind, plus, minus) = match job {
                Job::AddChecks => ("tests/test_spaces.py", FileChangeKind::Added, 48, 0),
                Job::WriteDocs => ("docs/digit-repair.md", FileChangeKind::Added, 36, 0),
                _ => ("src/pipeline/rules.py", FileChangeKind::Modified, 9, 2),
            };
            files.push(FileChange {
                path: path.into(),
                kind,
                insertions: plus,
                deletions: minus,
            });
            if job == Job::FixBug {
                files.push(FileChange {
                    path: "tests/test_rules.py".into(),
                    kind: FileChangeKind::Modified,
                    insertions: 14,
                    deletions: 0,
                });
            }
        }
        if run.state == RunState::Completed {
            ev(
                5,
                Phase::Outcome,
                EventKind::State,
                EventStatus::Ok,
                "Run completed",
                "",
            );
            if job != Job::Answer {
                let approved = self.approved.contains(&url);
                if approved {
                    ev(
                        6,
                        Phase::Human,
                        EventKind::Approval,
                        EventStatus::Ok,
                        &format!("PR #{number} marked ready for review"),
                        "approved in Ronin Desktop",
                    );
                }
                pr = Some(PrInfo {
                    url: url.clone(),
                    number,
                    state: if approved { "open" } else { "draft" }.into(),
                    checks: Some("passing".into()),
                    review: None,
                    merged_at: None,
                    updated_at: now,
                });
            }
        }
        let summary = (run.state == RunState::Completed && job != Job::Answer).then(|| {
            format!(
                "Ask:     {}\nDone:    - Opened draft PR #{number}: {} file(s)\n         - Baseline green: `{check}` (pass)\n         - copilot made the change in 1 attempt(s); Ronin checked it\n         - Full verification passed: `{check}` (pass)\nNext:    Review draft PR #{number}\n",
                task.title,
                files.len()
            )
        });
        for e in out.iter_mut().filter(|e| e.kind == EventKind::PullRequest) {
            e.link = Some(url.clone());
        }
        (out, pr, files, summary)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::today::build;

    #[test]
    fn sample_tasks_fill_every_part_of_today() {
        let mut s = Sample::new();
        let (t, r, d) = s.snapshot();
        let today = build(&t, &r, &d, &[], None, Utc::now());
        assert_eq!(today.tasks.len(), 5);
        assert_eq!(today.waiting.len(), 1, "the checks task waits for the reviewer");
        assert_eq!(today.needs_you.len(), 1, "the reply to post");
        assert_eq!(today.projects, 3);

        s.start("PAY-41");
        s.start("acme/supplier-onboarding-service#4");
        let (t, r, d) = s.snapshot();
        let today = build(&t, &r, &d, &[], None, Utc::now());
        assert_eq!(today.working.len(), 1, "one at a time");
        assert_eq!(today.tasks.iter().filter(|c| c.state == "queued").count(), 1);

        let id = match &today.needs_you[0] {
            crate::today::NeedsYou::Reply { draft_id, .. } => draft_id.clone(),
            other => panic!("{other:?}"),
        };
        s.post(&id);
        assert!(s.snapshot().2.is_empty());
    }
}

#[cfg(test)]
mod contract {
    use super::*;
    use crate::today::build;

    /// The names the window's script reads. Run with `--ignored --nocapture` to print a fixture.
    #[test]
    fn today_serializes_with_the_names_the_window_reads() {
        let mut s = Sample::new();
        s.start("PAY-41");
        let (t, r, d) = s.snapshot();
        let json = serde_json::to_value(build(&t, &r, &d, &[], None, Utc::now())).unwrap();
        for key in ["needsYou", "working", "tasks", "waiting", "projects"] {
            assert!(json.get(key).is_some(), "{key}");
        }
        assert_eq!(json["needsYou"][0]["kind"], "reply");
        assert!(json["needsYou"][0]["draftId"].is_string());
        let card = &json["tasks"][0];
        for key in [
            "key", "shortKey", "tracker", "source", "title", "plain", "job", "mode", "project", "state",
        ] {
            assert!(card.get(key).is_some(), "card.{key}");
        }
        assert!(json["working"][0]["stepLabel"].is_string());
    }

    #[test]
    #[ignore]
    fn dump_sample_today() {
        let mut s = Sample::new();
        s.start("PAY-41");
        s.start("acme/supplier-onboarding-service#4");
        let (t, r, d) = s.snapshot();
        let plan = crate::schedule::Planned {
            key: "acme/supplier-onboarding-service#5".into(),
            tracker: TrackerKind::GitHub,
            title: "docs".into(),
            mode: ModeKind::Docs,
            at: Utc::now(),
        };
        println!(
            "{}",
            serde_json::to_string(&build(&t, &r, &d, &[plan], None, Utc::now())).unwrap()
        );
    }
}
