//! Autopilot: Ronin works through the tasks assigned to someone, one after another, while
//! nobody is at the computer, until it is turned off (or an end time, if one was set).
//!
//! It checks for tasks every `every_mins` and right after each task it ran settles, picks the
//! next eligible one (highest priority, then oldest) and queues it like a person pressing Start.
//! Nothing about what a run may do changes: it opens draft PRs only, every reply stays a draft,
//! and a task touching a sensitive area stops for a person while Autopilot moves on. It stops
//! itself rather than burn through the queue: limits per day, a cap on tries per task, and a
//! pause after failures in a row (an expired sign-in, the network down).
//!
//! Its state is a small JSON file next to Ronin's data, so it carries on after a restart. Every
//! switch on or off, every task picked and every task passed over is in the audit log.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use chrono::{DateTime, Datelike, Duration, Local, NaiveTime, Utc};
use ronin_core::audit::{Actor, AuditAction, AuditEntry};
use ronin_core::ids::RunId;
use ronin_core::job::Job;
use ronin_core::run::{Run, RunState};
use ronin_core::task::{Priority, Task, TaskQuery, TaskStatus, TrackerKind};
use ronin_core::traits::store::RunFilter;
use ronin_core::{Result, RoninError};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::{RunRequest, Scheduler};

pub const MIN_EVERY_MINS: u32 = 15;
pub const MAX_EVERY_MINS: u32 = 720;
/// Failed runs in a row (or failed fetches) before Autopilot pauses itself.
pub const FAILURES_TO_PAUSE: usize = 3;
/// Who Autopilot's runs are queued for, in the audit log and timelines.
pub const REQUESTED_BY: &str = "autopilot";
const RUNS_KEPT: usize = 1000;
const PULL_LIMIT: usize = 100;

/// How Autopilot works, chosen when it is turned on.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AutopilotSettings {
    /// How often it checks for tasks while idle, in minutes.
    pub every_mins: u32,
    /// Turn off at this time. `None`: until someone turns it off.
    pub until: Option<DateTime<Utc>>,
    pub max_tasks_per_day: u32,
    pub max_cost_per_day_usd: f64,
    /// Runs per task before Autopilot leaves it for a person.
    pub max_tries: u32,
    /// Only tasks with this label. `None`: every task assigned.
    pub only_label: Option<String>,
    /// Never tasks with this label.
    pub skip_label: String,
    /// Whose tasks, as the tracker names them. `None`: every open task.
    pub assignee: Option<String>,
    /// Where tasks come from. `None` is filled in with the default tracker when turned on.
    pub tracker: Option<TrackerKind>,
    /// Starts tasks only between these local times. `None`: around the clock.
    pub hours: Option<WorkHours>,
    /// Starts tasks only Monday to Friday.
    pub weekdays_only: bool,
}

/// Local times of day, `HH:MM`, Autopilot may start tasks between (`from` up to `to`; past
/// midnight when `to` comes first, as in 22:00 to 06:00). A task already started finishes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkHours {
    pub from: String,
    pub to: String,
}

fn hhmm(text: &str) -> Option<NaiveTime> {
    NaiveTime::parse_from_str(text.trim(), "%H:%M").ok()
}

impl WorkHours {
    /// `08:00-20:00` (also `8:00 to 20:00`); `any`, `always` or empty: around the clock.
    pub fn parse(text: &str) -> Result<Option<Self>> {
        let t = text.trim().to_lowercase();
        if t.is_empty() || t == "any" || t == "always" || t == "around the clock" {
            return Ok(None);
        }
        let (from, to) = t
            .split_once('-')
            .or_else(|| t.split_once(" to "))
            .ok_or_else(|| RoninError::invalid_input(format!("working hours `{text}`: use 08:00-20:00")))?;
        let hours = Self {
            from: from.trim().to_string(),
            to: to.trim().to_string(),
        };
        hours.times()?;
        Ok(Some(hours))
    }

    fn times(&self) -> Result<(NaiveTime, NaiveTime)> {
        match (hhmm(&self.from), hhmm(&self.to)) {
            (Some(f), Some(t)) if f != t => Ok((f, t)),
            _ => Err(RoninError::invalid_input(format!(
                "working hours {} to {}: use two different times like 08:00 and 20:00",
                self.from, self.to
            ))),
        }
    }
}

impl Default for AutopilotSettings {
    fn default() -> Self {
        Self {
            every_mins: 30,
            until: None,
            max_tasks_per_day: 8,
            max_cost_per_day_usd: 20.0,
            max_tries: 2,
            only_label: None,
            skip_label: "ronin-skip".into(),
            assignee: None,
            tracker: None,
            hours: None,
            weekdays_only: false,
        }
    }
}

impl AutopilotSettings {
    pub fn check(&self, now: DateTime<Utc>) -> Result<()> {
        let bad = |m: String| Err(RoninError::invalid_input(m));
        if !(MIN_EVERY_MINS..=MAX_EVERY_MINS).contains(&self.every_mins) {
            return bad(format!(
                "check every {MIN_EVERY_MINS} to {MAX_EVERY_MINS} minutes, not {}",
                self.every_mins
            ));
        }
        if !(1..=50).contains(&self.max_tasks_per_day) {
            return bad("at most 1 to 50 tasks a day".into());
        }
        if !(self.max_cost_per_day_usd.is_finite()
            && self.max_cost_per_day_usd > 0.0
            && self.max_cost_per_day_usd <= 1000.0)
        {
            return bad("the daily cost cap must be more than $0 and at most $1000".into());
        }
        if !(1..=5).contains(&self.max_tries) {
            return bad("1 to 5 tries per task".into());
        }
        if self.until.is_some_and(|u| u <= now) {
            return bad("the end time has already passed".into());
        }
        if self.tracker.is_none() {
            return bad("no tracker to fetch tasks from".into());
        }
        if let Some(h) = &self.hours {
            h.times()?;
        }
        Ok(())
    }

    /// May it start a task at `now`?
    pub fn working_at(&self, now: DateTime<Local>) -> bool {
        if self.weekdays_only && now.weekday().number_from_monday() > 5 {
            return false;
        }
        match self.hours.as_ref().and_then(|h| h.times().ok()) {
            None => true,
            Some((from, to)) => {
                let t = now.time();
                if from < to {
                    t >= from && t < to
                } else {
                    t >= from || t < to
                }
            }
        }
    }

    /// The next time after `now` it may start a task: where its hours begin on a working day.
    pub fn next_working(&self, now: DateTime<Local>) -> DateTime<Local> {
        let start = self
            .hours
            .as_ref()
            .and_then(|h| h.times().ok())
            .map_or(NaiveTime::MIN, |(from, _)| from);
        (0..8)
            .filter_map(|d| {
                (now.date_naive() + Duration::days(d))
                    .and_time(start)
                    .and_local_timezone(Local)
                    .earliest()
            })
            .find(|at| *at > now && self.working_at(*at))
            .unwrap_or_else(|| now + Duration::hours(1))
    }

    /// The hours in a few words: "around the clock", "08:00 to 20:00, Monday to Friday".
    pub fn hours_text(&self) -> String {
        let hours = self
            .hours
            .as_ref()
            .map_or_else(|| "around the clock".to_string(), |h| format!("{} to {}", h.from, h.to));
        if self.weekdays_only {
            format!("{hours}, Monday to Friday")
        } else {
            hours
        }
    }
}

/// A run Autopilot queued.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AutoRun {
    pub run_id: RunId,
    pub task_key: String,
    pub title: String,
    pub queued_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct State {
    on: bool,
    since: Option<DateTime<Utc>>,
    by: Option<String>,
    settings: AutopilotSettings,
    paused: Option<String>,
    next_check: Option<DateTime<Utc>>,
    last_check: Option<DateTime<Utc>>,
    /// Since it was last turned on, oldest first.
    runs: Vec<AutoRun>,
    /// Tasks passed over at the last check, and why.
    skipped: BTreeMap<String, String>,
    pull_failures: u32,
    last_error: Option<String>,
    /// When it was last turned on (or resumed): failures before that don't pause it again.
    resumed_at: Option<DateTime<Utc>>,
}

/// One task in the report.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ReportItem {
    pub run_id: RunId,
    pub task_key: String,
    pub title: String,
    pub state: RunState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Skip {
    pub task_key: String,
    pub why: String,
}

/// What Autopilot did since it was (last) turned on: what a person reads when they come back.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AutopilotReport {
    pub since: Option<DateTime<Utc>>,
    /// Finished: a draft PR waits for review, or a draft answer waits to be posted.
    pub done: Vec<ReportItem>,
    /// Stopped for a person, failed, or cancelled.
    pub stopped: Vec<ReportItem>,
    /// Queued or working now.
    pub running: Option<ReportItem>,
    pub skipped: Vec<Skip>,
    pub cost_usd: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AutopilotStatus {
    pub on: bool,
    pub since: Option<DateTime<Utc>>,
    pub by: Option<String>,
    pub settings: AutopilotSettings,
    pub paused: Option<String>,
    /// What it is doing, in one sentence.
    pub doing: String,
    pub next_check: Option<DateTime<Utc>>,
    pub today_tasks: u32,
    pub today_cost_usd: f64,
    pub report: AutopilotReport,
}

/// Holds Autopilot's state; `Scheduler::serve` calls [`Autopilot::step`] every few seconds.
pub struct Autopilot {
    path: Option<PathBuf>,
    state: Mutex<State>,
    stepping: AtomicBool,
    /// The file's modified time as last read or written: a change by another process (`ronin
    /// autopilot on` in a terminal while the engine runs) is read before the next look.
    seen: Mutex<Option<std::time::SystemTime>>,
}

fn modified(path: &Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// Settled, as far as Autopilot is concerned: nothing more will happen without a person.
fn settled(state: RunState) -> bool {
    state.is_terminal() || matches!(state, RunState::Blocked | RunState::Paused)
}

fn rank(p: Priority) -> u8 {
    match p {
        Priority::Highest => 5,
        Priority::High => 4,
        Priority::Medium | Priority::Unknown => 3,
        Priority::Low => 2,
        Priority::Lowest => 1,
    }
}

/// The next task to work on and why each other task was passed over. Pure, for tests.
/// `runs`: every run Ronin has (newest last or in any order); `tries`: Autopilot's runs per task.
pub fn choose<'a>(
    tasks: &'a [Task],
    runs: &[Run],
    tries: &HashMap<String, u32>,
    settings: &AutopilotSettings,
) -> (Option<&'a Task>, BTreeMap<String, String>) {
    let mut latest: HashMap<&str, &Run> = HashMap::new();
    for run in runs.iter().filter(|r| !r.dry_run) {
        let slot = latest.entry(run.task_key.as_str()).or_insert(run);
        if run.created_at > slot.created_at {
            *slot = run;
        }
    }
    let mut ordered: Vec<&Task> = tasks.iter().collect();
    ordered.sort_by(|a, b| {
        rank(b.priority)
            .cmp(&rank(a.priority))
            .then(a.created_at.cmp(&b.created_at))
    });
    let mut skipped = BTreeMap::new();
    let mut pick = None;
    for task in ordered {
        let key = task.key();
        if !matches!(task.status, TaskStatus::Todo | TaskStatus::InProgress) {
            continue;
        }
        if let Some(me) = &settings.assignee
            && !task.assignee.as_deref().is_some_and(|a| a.eq_ignore_ascii_case(me))
        {
            continue;
        }
        let has = |label: &str| task.labels.iter().any(|l| l.eq_ignore_ascii_case(label));
        if let Some(only) = &settings.only_label
            && !has(only)
        {
            continue;
        }
        let why = if !settings.skip_label.is_empty() && has(&settings.skip_label) {
            Some(format!("labelled `{}`", settings.skip_label))
        } else if task.repo.is_none() {
            Some("Ronin doesn't know which project this task is for".to_string())
        } else {
            match latest.get(key).map(|r| r.state) {
                Some(s) if !settled(s) => continue, // already queued or running
                Some(RunState::Blocked | RunState::Paused) => Some("stopped earlier and needs a person".to_string()),
                Some(RunState::Completed) => Some("already done; waiting for review".to_string()),
                Some(RunState::Cancelled) => Some("a person stopped it".to_string()),
                Some(RunState::Failed) if tries.get(key).copied().unwrap_or(0) >= settings.max_tries => {
                    Some(format!("tried {} times; needs a person", settings.max_tries))
                }
                _ => None,
            }
        };
        match why {
            Some(why) => {
                skipped.insert(key.to_string(), why);
            }
            None if pick.is_none() => pick = Some(task),
            None => {}
        }
    }
    (pick, skipped)
}

impl Autopilot {
    /// Loads the state kept at `path` (off when there is none). `None`: kept in memory only.
    pub fn load(path: Option<PathBuf>) -> Self {
        let state = path
            .as_deref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|text| serde_json::from_str::<State>(&text).ok())
            .unwrap_or_default();
        let seen = path.as_deref().and_then(modified);
        Self {
            path,
            state: Mutex::new(state),
            stepping: AtomicBool::new(false),
            seen: Mutex::new(seen),
        }
    }

    /// Reads the file again if another process changed it.
    fn refresh(&self) {
        let Some(path) = &self.path else { return };
        let now = modified(path);
        let mut seen = lock(&self.seen);
        if now == *seen {
            return;
        }
        if let Some(state) = std::fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str::<State>(&text).ok())
        {
            *lock(&self.state) = state;
        }
        *seen = now;
    }

    pub fn is_on(&self) -> bool {
        self.refresh();
        lock(&self.state).on
    }

    fn save(&self) {
        let Some(path) = &self.path else { return };
        let text = match serde_json::to_vec_pretty(&*lock(&self.state)) {
            Ok(text) => text,
            Err(e) => return tracing::warn!(error = %e, "autopilot state not saved"),
        };
        if let Err(e) = write_atomic(path, &text) {
            tracing::warn!(error = %e, path = %path.display(), "autopilot state not saved");
        }
        *lock(&self.seen) = modified(path);
    }

    async fn audit(
        &self,
        scheduler: &Scheduler,
        actor: Actor,
        action: AuditAction,
        subject: &str,
        details: serde_json::Value,
    ) {
        let entry = AuditEntry::new(actor, action, subject.to_string()).with_details(details);
        if let Err(e) = scheduler.services().store.append(entry).await {
            tracing::warn!(error = %e, "autopilot audit entry not written");
        }
    }

    /// Turns Autopilot on under `by`, or changes its settings while on (keeping what it did so
    /// far). Turning it on again also ends a pause.
    pub async fn turn_on(
        &self,
        scheduler: &Scheduler,
        settings: AutopilotSettings,
        by: &str,
    ) -> Result<AutopilotStatus> {
        let now = Utc::now();
        settings.check(now)?;
        self.refresh();
        {
            let mut s = lock(&self.state);
            if !s.on {
                s.since = Some(now);
                s.runs.clear();
                s.skipped.clear();
                s.last_check = None;
            }
            s.on = true;
            s.by = Some(by.to_string());
            s.settings = settings.clone();
            s.paused = None;
            s.resumed_at = Some(now);
            s.pull_failures = 0;
            s.last_error = None;
            s.next_check = Some(now);
        }
        self.save();
        self.audit(
            scheduler,
            Actor::Human { id: by.to_string() },
            AuditAction::AutopilotChanged,
            "on",
            json!({ "on": true, "settings": settings }),
        )
        .await;
        tracing::info!(by, every_mins = settings.every_mins, "autopilot on");
        self.status(scheduler).await
    }

    /// Turns Autopilot off; Ronin goes back to working only on what people start. The task it is
    /// on finishes, unless `stop_current`.
    pub async fn turn_off(&self, scheduler: &Scheduler, by: &str, stop_current: bool) -> Result<AutopilotStatus> {
        self.refresh();
        let runs = {
            let mut s = lock(&self.state);
            s.on = false;
            s.next_check = None;
            s.runs.clone()
        };
        self.save();
        let mut stopped = None;
        if stop_current {
            for r in runs.iter().rev() {
                if let Ok(run) = scheduler.services().store.get_run(r.run_id).await
                    && !settled(run.state)
                {
                    let _ = scheduler.cancel(run.id).await;
                    stopped = Some(run.task_key.clone());
                }
            }
        }
        self.audit(
            scheduler,
            Actor::Human { id: by.to_string() },
            AuditAction::AutopilotChanged,
            "off",
            json!({ "on": false, "stopped": stopped }),
        )
        .await;
        tracing::info!(by, "autopilot off");
        self.status(scheduler).await
    }

    async fn pause(&self, scheduler: &Scheduler, why: String) {
        lock(&self.state).paused = Some(why.clone());
        self.save();
        self.audit(
            scheduler,
            Actor::System,
            AuditAction::AutopilotChanged,
            "paused",
            json!({ "on": true, "paused": why }),
        )
        .await;
        tracing::warn!(why, "autopilot paused");
    }

    /// Its own runs as they stand now, newest first (the last 50).
    async fn current(&self, scheduler: &Scheduler, runs: &[AutoRun]) -> Vec<Run> {
        let mut out = Vec::new();
        for r in runs.iter().rev().take(50) {
            if let Ok(run) = scheduler.services().store.get_run(r.run_id).await {
                out.push(run);
            }
        }
        out
    }

    /// One look: queue the next task if it is time and nothing of Autopilot's is running.
    /// Returns the run it queued. Never two at once: a step already under way makes this a no-op.
    pub async fn step(&self, scheduler: &Scheduler) -> Result<Option<RunId>> {
        if self.stepping.swap(true, Ordering::AcqRel) {
            return Ok(None);
        }
        let result = self.step_inner(scheduler).await;
        self.stepping.store(false, Ordering::Release);
        result
    }

    async fn step_inner(&self, scheduler: &Scheduler) -> Result<Option<RunId>> {
        if scheduler.sleep().is_asleep() {
            return Ok(None);
        }
        self.refresh();
        let now = Utc::now();
        let (settings, runs, next_check, last_check, until_passed, resumed_at) = {
            let s = lock(&self.state);
            if !s.on || s.paused.is_some() {
                return Ok(None);
            }
            (
                s.settings.clone(),
                s.runs.clone(),
                s.next_check,
                s.last_check,
                s.settings.until.is_some_and(|u| u <= now),
                s.resumed_at,
            )
        };
        if until_passed {
            self.turn_off(scheduler, REQUESTED_BY, false).await?;
            return Ok(None);
        }
        // Outside its working hours: nothing new starts; look again when they begin.
        let local = now.with_timezone(&Local);
        if !settings.working_at(local) {
            let next = settings.next_working(local).with_timezone(&Utc);
            if next_check != Some(next) {
                lock(&self.state).next_check = Some(next);
                self.save();
            }
            return Ok(None);
        }
        let current = self.current(scheduler, &runs).await;
        // One at a time: wait while one of its runs is queued or working.
        if current.iter().any(|r| !settled(r.state)) {
            return Ok(None);
        }
        // Right after a run settles, look again without waiting for the interval.
        let settled_since = current
            .first()
            .map(|r| r.finished_at.unwrap_or(r.updated_at))
            .is_some_and(|at| last_check.is_none_or(|l| at > l));
        if !(next_check.is_none_or(|n| n <= now) || settled_since) {
            return Ok(None);
        }
        let streak: Vec<&Run> = current
            .iter()
            .filter(|r| resumed_at.is_none_or(|at| r.created_at >= at))
            .take_while(|r| r.state == RunState::Failed)
            .collect();
        if streak.len() >= FAILURES_TO_PAUSE {
            let error = streak[0].error.clone().unwrap_or_else(|| "no details".into());
            self.pause(
                scheduler,
                format!("the last {FAILURES_TO_PAUSE} tasks failed (last: {error})"),
            )
            .await;
            return Ok(None);
        }
        let (count, cost) = today(&runs, &current);
        if count >= settings.max_tasks_per_day || cost >= settings.max_cost_per_day_usd {
            let mut s = lock(&self.state);
            s.next_check = Some(next_local_midnight());
            s.last_check = Some(now);
            drop(s);
            self.save();
            return Ok(None);
        }
        {
            let mut s = lock(&self.state);
            s.last_check = Some(now);
            s.next_check = Some(now + Duration::minutes(i64::from(settings.every_mins)));
        }
        let tasks = match self.pull(scheduler, &settings).await {
            Ok(tasks) => {
                let mut s = lock(&self.state);
                s.pull_failures = 0;
                s.last_error = None;
                tasks
            }
            Err(e) => {
                let failures = {
                    let mut s = lock(&self.state);
                    s.pull_failures += 1;
                    s.last_error = Some(e.to_string());
                    s.pull_failures
                };
                self.save();
                if failures as usize >= FAILURES_TO_PAUSE {
                    self.pause(
                        scheduler,
                        format!("couldn't fetch tasks {failures} times in a row ({e})"),
                    )
                    .await;
                }
                return Ok(None);
            }
        };
        let all = scheduler.services().store.list_runs(&RunFilter::default()).await?;
        let mut tries: HashMap<String, u32> = HashMap::new();
        for r in &runs {
            *tries.entry(r.task_key.clone()).or_default() += 1;
        }
        let (pick, skipped) = choose(&tasks, &all, &tries, &settings);
        let new_skips: Vec<(String, String)> = {
            let mut s = lock(&self.state);
            let fresh = skipped
                .iter()
                .filter(|(k, why)| s.skipped.get(*k) != Some(*why))
                .map(|(k, w)| (k.clone(), w.clone()))
                .collect();
            s.skipped = skipped;
            fresh
        };
        for (key, why) in new_skips {
            self.audit(
                scheduler,
                Actor::System,
                AuditAction::AutopilotSkipped,
                &key,
                json!({ "why": why }),
            )
            .await;
        }
        let Some(task) = pick else {
            self.save();
            return Ok(None);
        };
        let job = Job::of(task);
        let mut request = RunRequest::new(job.mode());
        request.requested_by = Some(REQUESTED_BY.into());
        let run = match scheduler.enqueue(task, request).await {
            Ok(run) => run,
            Err(e) => {
                self.save();
                return Err(e);
            }
        };
        {
            let mut s = lock(&self.state);
            s.runs.push(AutoRun {
                run_id: run.id,
                task_key: task.key().to_string(),
                title: task.title.clone(),
                queued_at: now,
            });
            let extra = s.runs.len().saturating_sub(RUNS_KEPT);
            s.runs.drain(..extra);
        }
        self.save();
        let entry = AuditEntry::new(Actor::System, AuditAction::AutopilotPicked, task.key().to_string())
            .with_run(run.id)
            .with_task(run.task_id)
            .with_details(json!({ "job": job.label(), "mode": run.mode }));
        if let Err(e) = scheduler.services().store.append(entry).await {
            tracing::warn!(error = %e, "autopilot audit entry not written");
        }
        tracing::info!(task = %task.key(), mode = %run.mode, "autopilot picked a task");
        Ok(Some(run.id))
    }

    /// Fetches the open tasks Autopilot may take and stores them.
    async fn pull(&self, scheduler: &Scheduler, settings: &AutopilotSettings) -> Result<Vec<Task>> {
        let kind = settings
            .tracker
            .ok_or_else(|| RoninError::invalid_input("no tracker to fetch tasks from"))?;
        let tracker = scheduler.services().tracker(kind)?;
        let query = TaskQuery {
            assignee: settings.assignee.clone(),
            statuses: vec![TaskStatus::Todo, TaskStatus::InProgress],
            labels: settings.only_label.iter().cloned().collect(),
            limit: PULL_LIMIT,
            ..TaskQuery::default()
        };
        let pulled = tracker.pull(&query).await?;
        let store = &scheduler.services().store;
        let mut stored = Vec::with_capacity(pulled.len());
        for mut task in pulled {
            task.id = store.upsert_task(&task).await?;
            stored.push(task);
        }
        let entry = AuditEntry::new(Actor::System, AuditAction::TaskPulled, kind.to_string())
            .with_details(json!({ "count": stored.len(), "by": REQUESTED_BY }));
        let _ = store.append(entry).await;
        Ok(stored)
    }

    /// Where Autopilot stands and what it did since it was turned on.
    pub async fn status(&self, scheduler: &Scheduler) -> Result<AutopilotStatus> {
        self.refresh();
        let s = lock(&self.state).clone();
        let current = self.current(scheduler, &s.runs).await;
        let by_id: HashMap<RunId, &Run> = current.iter().map(|r| (r.id, r)).collect();
        let ids: std::collections::HashSet<RunId> = s.runs.iter().map(|r| r.run_id).collect();
        let audit = ronin_core::timeline::audit_for_runs(scheduler.services().store.as_ref(), &ids)
            .await
            .unwrap_or_default();
        let pr_of = |id: RunId| {
            audit
                .iter()
                .filter(|e| e.run_id == Some(id) && e.action == AuditAction::PrOpened)
                .map(|e| e.subject.clone())
                .next_back()
        };
        let mut report = AutopilotReport {
            since: s.since,
            done: Vec::new(),
            stopped: Vec::new(),
            running: None,
            skipped: s
                .skipped
                .iter()
                .map(|(k, w)| Skip {
                    task_key: k.clone(),
                    why: w.clone(),
                })
                .collect(),
            cost_usd: 0.0,
        };
        for r in &s.runs {
            let Some(run) = by_id.get(&r.run_id) else { continue };
            report.cost_usd += run.usage.cost.dollars();
            let item = ReportItem {
                run_id: r.run_id,
                task_key: r.task_key.clone(),
                title: r.title.clone(),
                state: run.state,
                pr_url: pr_of(r.run_id),
                error: run.error.clone(),
            };
            match run.state {
                RunState::Completed => report.done.push(item),
                st if settled(st) => report.stopped.push(item),
                _ => report.running = Some(item),
            }
        }
        let (today_tasks, today_cost) = today(&s.runs, &current);
        let at = |t: DateTime<Utc>| {
            let local = t.with_timezone(&Local);
            if local.date_naive() == Local::now().date_naive() {
                local.format("%H:%M").to_string()
            } else {
                local.format("%a %H:%M").to_string()
            }
        };
        let sleep = scheduler.sleep().status();
        let now_local = Local::now();
        let doing = if !s.on {
            "Autopilot is off.".to_string()
        } else if let Some(why) = &s.paused {
            format!("Paused: {why}. Turn Autopilot on again to carry on.")
        } else if let Some(r) = &report.running {
            format!("Working on {} {}.", r.task_key, r.title)
        } else if sleep.asleep {
            match sleep.until {
                Some(u) => format!("Waiting while Ronin sleeps; carries on when it wakes at {}.", at(u)),
                None => "Waiting while Ronin sleeps; carries on when it is woken.".to_string(),
            }
        } else if !s.settings.working_at(now_local) {
            format!(
                "Outside working hours ({}); carries on at {}.",
                s.settings.hours_text(),
                at(s.settings.next_working(now_local).with_timezone(&Utc))
            )
        } else if today_tasks >= s.settings.max_tasks_per_day || today_cost >= s.settings.max_cost_per_day_usd {
            "Done for today (it reached today's limit); it carries on tomorrow.".to_string()
        } else {
            match s.next_check {
                Some(n) if n > Utc::now() => format!("Waiting for tasks; next check at {}.", at(n)),
                _ => "Checking for tasks.".to_string(),
            }
        };
        Ok(AutopilotStatus {
            on: s.on,
            since: s.since,
            by: s.by,
            settings: s.settings,
            paused: s.paused,
            doing,
            next_check: s.next_check.filter(|_| s.on),
            today_tasks,
            today_cost_usd: today_cost,
            report,
        })
    }
}

/// Tasks Autopilot queued today (local time) and what its runs cost today.
fn today(runs: &[AutoRun], current: &[Run]) -> (u32, f64) {
    let day = Local::now().date_naive();
    let todays: Vec<&AutoRun> = runs
        .iter()
        .filter(|r| r.queued_at.with_timezone(&Local).date_naive() == day)
        .collect();
    let cost = todays
        .iter()
        .filter_map(|r| current.iter().find(|c| c.id == r.run_id))
        .map(|c| c.usage.cost.dollars())
        .sum();
    (todays.len() as u32, cost)
}

fn next_local_midnight() -> DateTime<Utc> {
    let tomorrow = Local::now().date_naive() + Duration::days(1);
    tomorrow
        .and_hms_opt(0, 0, 0)
        .and_then(|t| t.and_local_timezone(Local).earliest())
        .map_or_else(|| Utc::now() + Duration::hours(1), |t| t.with_timezone(&Utc))
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ronin_core::budget::Budget;
    use ronin_core::mode::ModeKind;
    use ronin_core::repo::{RepoRef, ScmKind};
    use ronin_core::task::ExternalRef;

    fn task(key: &str, priority: Priority, age_days: i64) -> Task {
        let mut t = Task::new(ExternalRef::new(TrackerKind::Jira, key), format!("Task {key}"));
        t.repo = Some(RepoRef::new(ScmKind::GitHub, "acme", "api"));
        t.priority = priority;
        t.assignee = Some("asha".into());
        t.created_at = Utc::now() - Duration::days(age_days);
        t
    }

    fn run(t: &Task, state: RunState) -> Run {
        let mut r = Run::new(t, ModeKind::BugFix, Budget::default());
        r.state = state;
        r
    }

    fn settings() -> AutopilotSettings {
        AutopilotSettings {
            assignee: Some("Asha".into()),
            tracker: Some(TrackerKind::Jira),
            ..AutopilotSettings::default()
        }
    }

    #[test]
    fn picks_the_most_urgent_then_the_oldest() {
        let tasks = vec![
            task("P-1", Priority::Medium, 10),
            task("P-2", Priority::High, 1),
            task("P-3", Priority::High, 5),
        ];
        let (pick, skipped) = choose(&tasks, &[], &HashMap::new(), &settings());
        assert_eq!(pick.unwrap().key(), "P-3");
        assert!(skipped.is_empty());
    }

    #[test]
    fn passes_over_tasks_that_need_a_person_and_says_why() {
        let mut skip = task("P-1", Priority::Highest, 9);
        skip.labels = vec!["Ronin-Skip".into()];
        let mut nowhere = task("P-2", Priority::Highest, 8);
        nowhere.repo = None;
        let blocked = task("P-3", Priority::Highest, 7);
        let done = task("P-4", Priority::Highest, 6);
        let failed_twice = task("P-5", Priority::Highest, 5);
        let failed_once = task("P-6", Priority::Highest, 4);
        let running = task("P-7", Priority::Highest, 3);
        let mut theirs = task("P-8", Priority::Highest, 2);
        theirs.assignee = Some("ravi".into());
        let runs = vec![
            run(&blocked, RunState::Blocked),
            run(&done, RunState::Completed),
            run(&failed_twice, RunState::Failed),
            run(&failed_once, RunState::Failed),
            run(&running, RunState::Executing),
        ];
        let tries = HashMap::from([("P-5".to_string(), 2), ("P-6".to_string(), 1)]);
        let tasks = vec![skip, nowhere, blocked, done, failed_twice, failed_once, running, theirs];
        let (pick, skipped) = choose(&tasks, &runs, &tries, &settings());
        assert_eq!(pick.unwrap().key(), "P-6", "one failure: tried again");
        assert_eq!(skipped.len(), 5, "{skipped:?}");
        assert!(skipped["P-1"].contains("ronin-skip"));
        assert!(skipped["P-2"].contains("project"));
        assert!(skipped["P-3"].contains("needs a person"));
        assert!(skipped["P-4"].contains("waiting for review"));
        assert!(skipped["P-5"].contains("tried 2 times"));
        assert!(!skipped.contains_key("P-7"), "already running: not a skip");
        assert!(!skipped.contains_key("P-8"), "someone else's: not listed");
    }

    #[test]
    fn only_label_keeps_to_tasks_marked_for_autopilot() {
        let mut marked = task("P-1", Priority::Low, 1);
        marked.labels = vec!["ronin".into()];
        let tasks = vec![task("P-2", Priority::Highest, 9), marked];
        let only = AutopilotSettings {
            only_label: Some("ronin".into()),
            ..settings()
        };
        assert_eq!(choose(&tasks, &[], &HashMap::new(), &only).0.unwrap().key(), "P-1");
    }

    #[test]
    fn working_hours_say_when_it_may_start_tasks() {
        let at = |d: u32, h: u32, m: u32| {
            // December 2026: the 7th is a Monday, the 12th a Saturday.
            chrono::NaiveDate::from_ymd_opt(2026, 12, d)
                .unwrap()
                .and_hms_opt(h, m, 0)
                .unwrap()
                .and_local_timezone(Local)
                .earliest()
                .unwrap()
        };
        let day = AutopilotSettings {
            hours: WorkHours::parse("08:00-20:00").unwrap(),
            weekdays_only: true,
            ..settings()
        };
        assert!(day.working_at(at(7, 9, 0)));
        assert!(!day.working_at(at(7, 20, 0)), "up to 20:00, not at it");
        assert!(!day.working_at(at(12, 10, 0)), "Saturday");
        assert_eq!(day.next_working(at(7, 21, 0)), at(8, 8, 0));
        assert_eq!(day.next_working(at(11, 21, 0)), at(14, 8, 0), "Friday night: Monday");
        assert_eq!(day.hours_text(), "08:00 to 20:00, Monday to Friday");

        let night = AutopilotSettings {
            hours: WorkHours::parse("22:00 to 06:00").unwrap(),
            ..settings()
        };
        assert!(night.working_at(at(7, 23, 0)) && night.working_at(at(8, 5, 59)));
        assert!(!night.working_at(at(8, 12, 0)));
        assert_eq!(night.next_working(at(8, 12, 0)), at(8, 22, 0));

        assert!(settings().working_at(at(12, 3, 0)), "around the clock by default");
        assert_eq!(WorkHours::parse("any").unwrap(), None);
        assert!(WorkHours::parse("8 till late").is_err());
        assert!(WorkHours::parse("09:00-09:00").is_err());
    }

    #[test]
    fn settings_are_checked() {
        let now = Utc::now();
        assert!(settings().check(now).is_ok());
        let bad = |s: AutopilotSettings| s.check(now).is_err();
        assert!(bad(AutopilotSettings {
            every_mins: 5,
            ..settings()
        }));
        assert!(bad(AutopilotSettings {
            every_mins: 721,
            ..settings()
        }));
        assert!(bad(AutopilotSettings {
            max_cost_per_day_usd: 0.0,
            ..settings()
        }));
        assert!(bad(AutopilotSettings {
            max_tries: 0,
            ..settings()
        }));
        assert!(bad(AutopilotSettings {
            until: Some(now - Duration::minutes(1)),
            ..settings()
        }));
        assert!(bad(AutopilotSettings {
            tracker: None,
            ..settings()
        }));
    }
}
