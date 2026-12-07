//! Ronin Desktop: the operator's Today and Task screens, the reviewer's view, History, Settings
//! and first-launch Setup, and the tray app that keeps Ronin working.
//!
//! The window is plain HTML (`ui/`); everything it shows comes from the commands here. Real
//! work goes through Ronin's own engine (`ronin serve --api`), started and stopped by this app;
//! settings go through the `ronin` CLI.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod api;
mod connections;
mod engine;
mod keep_awake;
mod sample;
mod schedule;
mod screens;
mod today;

use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use chrono::{DateTime, Local, Timelike, Utc};
use ronin_core::mode::ModeKind;
use ronin_core::task::TrackerKind;
use serde::{Deserialize, Serialize};
use tauri::menu::{Menu, MenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, Emitter, Manager, RunEvent, State, WindowEvent};

use crate::api::Api;
use crate::connections::{Connections, Found, SetupView};
use crate::sample::Sample;
use crate::schedule::{Daily, Planned, Settings};
use crate::screens::{HistoryRow, Package, TaskView, TimelineView};
use crate::today::Today;

enum Source {
    Starting,
    /// No `config.toml` yet: the first-launch screen. `exe` is `None` for the sample Setup.
    Setup {
        exe: Option<PathBuf>,
        found: Box<Found>,
    },
    Live {
        api: Api,
        exe: PathBuf,
    },
    Sample {
        sample: Box<Sample>,
        why: String,
    },
}

struct AppState {
    source: Mutex<Source>,
    settings: Mutex<Settings>,
    settings_path: PathBuf,
    engine: Mutex<Option<tokio::process::Child>>,
    /// A message for the top of the window: a fetch that failed, a start that didn't happen.
    note: Mutex<Option<String>>,
    fetching: Mutex<bool>,
    /// Autopilot as last seen from the engine (`None`: not known, or a Ronin without it).
    autopilot: Mutex<Option<serde_json::Value>>,
    /// What Autopilot did, shown on Today after it is turned off until dismissed.
    autopilot_report: Mutex<Option<serde_json::Value>>,
    /// Sleep as last seen from the engine (`asleep`, `until`…).
    sleep: Mutex<Option<serde_json::Value>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl AppState {
    fn new() -> Self {
        let settings_path = engine::config_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join("desktop.json");
        Self {
            source: Mutex::new(Source::Starting),
            settings: Mutex::new(Settings::load(&settings_path)),
            settings_path,
            engine: Mutex::new(None),
            note: Mutex::new(None),
            fetching: Mutex::new(false),
            autopilot: Mutex::new(None),
            autopilot_report: Mutex::new(None),
            sleep: Mutex::new(None),
        }
    }

    fn api(&self) -> Option<(Api, PathBuf)> {
        match &*lock(&self.source) {
            Source::Live { api, exe } => Some((api.clone(), exe.clone())),
            _ => None,
        }
    }

    fn save_settings(&self) {
        let settings = lock(&self.settings).clone();
        if let Err(e) = settings.save(&self.settings_path) {
            *lock(&self.note) = Some(format!("Couldn't save your plan ({e})."));
        }
    }

    /// Who approves, as recorded in Ronin's audit log.
    fn actor(&self) -> String {
        lock(&self.settings)
            .me
            .clone()
            .or_else(|| std::env::var("USERNAME").ok())
            .or_else(|| std::env::var("USER").ok())
            .unwrap_or_else(|| "operator".into())
    }

    async fn start_task(&self, key: &str, tracker: TrackerKind, mode: ModeKind) -> Result<(), String> {
        self.start_with(key, tracker, mode, None).await
    }

    /// Starts a task; `ask` is what the operator or reviewer told Ronin on top of it.
    async fn start_with(
        &self,
        key: &str,
        tracker: TrackerKind,
        mode: ModeKind,
        ask: Option<&str>,
    ) -> Result<(), String> {
        self.queue(key, tracker, mode, ask, None).await
    }

    /// Queues a run in Ronin, now or (`start_at`) planned for later. In sample mode only now.
    async fn queue(
        &self,
        key: &str,
        tracker: TrackerKind,
        mode: ModeKind,
        ask: Option<&str>,
        start_at: Option<DateTime<Utc>>,
    ) -> Result<(), String> {
        let had_plan = {
            let mut settings = lock(&self.settings);
            let before = settings.planned.len();
            settings.unplan(key, tracker);
            settings.planned.len() != before
        };
        if had_plan {
            self.save_settings();
        }
        if let Some((api, _)) = self.api() {
            let run = api.start(key, tracker, mode, ask, start_at).await?;
            // A Ronin from before planned runs ignores the time and would start it right away.
            if start_at.is_some() && run.start_at.is_none() {
                let _ = api.cancel(&run.id.to_string()).await;
                return Err("This copy of Ronin is too old to plan tasks for later. Update Ronin.".into());
            }
            return Ok(());
        }
        match &mut *lock(&self.source) {
            Source::Sample { sample, .. } => {
                sample.start_with(key, ask.map(str::to_string));
                Ok(())
            }
            _ => Err("Ronin is still starting. Try again in a moment.".into()),
        }
    }

    fn exe(&self) -> Option<PathBuf> {
        match &*lock(&self.source) {
            Source::Live { exe, .. } => Some(exe.clone()),
            Source::Setup { exe, .. } => exe.clone(),
            _ => None,
        }
    }

    fn is_sample(&self) -> bool {
        matches!(&*lock(&self.source), Source::Sample { .. })
    }

    fn autopilot_on(&self) -> bool {
        lock(&self.autopilot)
            .as_ref()
            .is_some_and(|a| a["on"].as_bool() == Some(true))
    }

    /// Asks the engine where Autopilot stands and remembers it.
    async fn refresh_autopilot(&self) -> Option<serde_json::Value> {
        let (api, _) = self.api()?;
        let status = api.autopilot().await.ok();
        lock(&self.autopilot).clone_from(&status);
        status
    }

    fn asleep(&self) -> bool {
        lock(&self.sleep)
            .as_ref()
            .is_some_and(|s| s["asleep"].as_bool() == Some(true))
    }

    /// Asks the engine whether Ronin is asleep and remembers it.
    async fn refresh_sleep(&self) -> Option<serde_json::Value> {
        let (api, _) = self.api()?;
        let status = api.sleep().await.ok();
        lock(&self.sleep).clone_from(&status);
        status
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct View {
    /// `starting`, `setup`, `live` or `sample`.
    status: &'static str,
    note: Option<String>,
    fetching: bool,
    greeting: String,
    date: String,
    /// `operator` or `reviewer`: where the window opens.
    role: Option<String>,
    /// The next daily start time, as a person says it, when they are on.
    next_start: Option<String>,
    /// Autopilot's status from the engine (`on`, `doing`, `settings`, `report`…).
    autopilot: Option<serde_json::Value>,
    /// What Autopilot did, after it was turned off, until dismissed.
    autopilot_report: Option<serde_json::Value>,
    /// Whether Ronin is asleep (`asleep`, `until`), from the engine.
    sleep: Option<serde_json::Value>,
    today: Option<Today>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Item {
    key: String,
    tracker: TrackerKind,
    mode: ModeKind,
    title: String,
}

fn greeting(me: Option<&str>) -> String {
    let part = match Local::now().hour() {
        0..=11 => "Good morning",
        12..=17 => "Good afternoon",
        _ => "Good evening",
    };
    match me {
        Some(name) if !name.is_empty() => {
            let mut c = name.chars();
            let name: String = c
                .next()
                .map(|f| f.to_uppercase().chain(c).collect())
                .unwrap_or_default();
            format!("{part}, {name}.")
        }
        _ => format!("{part}."),
    }
}

async fn view(state: &AppState) -> Result<View, String> {
    let (me, planned, role, next_start) = {
        let s = lock(&state.settings);
        let now = Local::now();
        let next = s.daily.next(now).map(|at| schedule::when(at, now));
        (s.me.clone(), s.planned.clone(), s.role.clone(), next)
    };
    let mut note = lock(&state.note).clone();
    let (status, data) = if let Some((api, _)) = state.api() {
        let (tasks, runs, drafts) = tokio::try_join!(api.tasks(), api.runs(), api.pending_drafts())?;
        ("live", Some((tasks, runs, drafts)))
    } else {
        match &*lock(&state.source) {
            Source::Sample { sample, why } => {
                note = Some(why.clone());
                ("sample", Some(sample.snapshot()))
            }
            Source::Setup { .. } => ("setup", None),
            _ => ("starting", None),
        }
    };
    let today = data.map(|(t, r, d)| today::build(&t, &r, &d, &planned, me.as_deref(), Utc::now()));
    let (autopilot, sleep) = if status == "live" {
        tokio::join!(state.refresh_autopilot(), state.refresh_sleep())
    } else {
        (None, None)
    };
    Ok(View {
        status,
        note,
        fetching: *lock(&state.fetching),
        greeting: greeting(me.as_deref()),
        date: Local::now().format("%A, %-d %B").to_string(),
        role,
        next_start: next_start.filter(|_| !state.autopilot_on() && !state.asleep()),
        autopilot,
        autopilot_report: lock(&state.autopilot_report).clone(),
        sleep,
        today,
    })
}

#[tauri::command]
async fn get_today(state: State<'_, AppState>) -> Result<View, String> {
    view(&state).await
}

#[tauri::command]
async fn refresh(state: State<'_, AppState>) -> Result<View, String> {
    if let Some((_, exe)) = state.api() {
        let me = lock(&state.settings).me.clone();
        *lock(&state.fetching) = true;
        let result = engine::pull(&exe, me.as_deref()).await;
        *lock(&state.fetching) = false;
        *lock(&state.note) = result.err();
    }
    view(&state).await
}

#[tauri::command]
async fn start(state: State<'_, AppState>, item: Item) -> Result<View, String> {
    state.start_task(&item.key, item.tracker, item.mode).await?;
    view(&state).await
}

/// "Let Ronin do all": queues every task; Ronin works through them one at a time per project.
#[tauri::command]
async fn start_all(state: State<'_, AppState>, items: Vec<Item>) -> Result<View, String> {
    let mut failed = Vec::new();
    for item in &items {
        if let Err(e) = state.start_task(&item.key, item.tracker, item.mode).await {
            failed.push(format!("{}: {e}", item.title));
        }
    }
    if !failed.is_empty() {
        *lock(&state.note) = Some(format!("Some tasks didn't start. {}", failed.join(" ")));
    }
    view(&state).await
}

/// "Start later": `day` is `today`, `tomorrow` or `YYYY-MM-DD` (absent: the next `at`). With
/// Ronin running the plan is a run in its queue with a start time (`run_id`: change that run's
/// time); in sample mode it is kept in `desktop.json`.
#[tauri::command]
async fn plan(
    state: State<'_, AppState>,
    item: Item,
    at: String,
    day: Option<String>,
    run_id: Option<String>,
) -> Result<View, String> {
    let when = schedule::pick(day.as_deref().unwrap_or_default(), &at, Local::now())?;
    if let Some((api, _)) = state.api() {
        match run_id {
            Some(id) => api.plan(&id, Some(when), &state.actor()).await.map(|_| ())?,
            None => {
                state
                    .queue(&item.key, item.tracker, item.mode, None, Some(when))
                    .await?
            }
        }
    } else {
        lock(&state.settings).plan(Planned {
            key: item.key,
            tracker: item.tracker,
            title: item.title,
            mode: item.mode,
            at: when,
        });
        state.save_settings();
    }
    view(&state).await
}

/// A planned task, started now instead of at its time.
#[tauri::command]
async fn start_now(state: State<'_, AppState>, item: Item, run_id: Option<String>) -> Result<View, String> {
    match (state.api(), run_id) {
        (Some((api, _)), Some(id)) => api.plan(&id, None, &state.actor()).await.map(|_| ())?,
        _ => state.start_task(&item.key, item.tracker, item.mode).await?,
    }
    view(&state).await
}

/// "Spread them over the day": 11:00, 13:00, 15:00… from the next whole hour on.
#[tauri::command]
async fn spread(state: State<'_, AppState>, items: Vec<Item>) -> Result<View, String> {
    let times = schedule::spread(items.len(), Local::now());
    let live = state.api().is_some();
    let mut failed = Vec::new();
    for (item, at) in items.into_iter().zip(times) {
        let Some(when) = schedule::next_time(&at, Local::now()) else {
            continue;
        };
        if live {
            if let Err(e) = state.queue(&item.key, item.tracker, item.mode, None, Some(when)).await {
                failed.push(format!("{}: {e}", item.title));
            }
        } else {
            lock(&state.settings).plan(Planned {
                key: item.key,
                tracker: item.tracker,
                title: item.title,
                mode: item.mode,
                at: when,
            });
        }
    }
    if !live {
        state.save_settings();
    }
    if !failed.is_empty() {
        *lock(&state.note) = Some(format!("Some tasks weren't planned. {}", failed.join(" ")));
    }
    view(&state).await
}

/// "Don't schedule": drops the plan. A planned run in Ronin's queue is cancelled before it starts.
#[tauri::command]
async fn unplan(
    state: State<'_, AppState>,
    key: String,
    tracker: TrackerKind,
    run_id: Option<String>,
) -> Result<View, String> {
    if let (Some((api, _)), Some(id)) = (state.api(), run_id.as_deref()) {
        api.cancel(id).await?;
    }
    lock(&state.settings).unplan(&key, tracker);
    state.save_settings();
    view(&state).await
}

// ---- Autopilot ---------------------------------------------------------------------------------

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AutopilotView {
    /// `live`, `sample` (Autopilot needs Ronin running), `starting` or `too_old`.
    status: &'static str,
    autopilot: Option<serde_json::Value>,
    start_at_sign_in: bool,
    /// Your name in the trackers: whose tasks Autopilot takes.
    me: Option<String>,
    /// What Autopilot did, after it was turned off, until dismissed.
    report: Option<serde_json::Value>,
    /// Whether Ronin is asleep: Autopilot waits while it is.
    sleep: Option<serde_json::Value>,
}

#[tauri::command]
async fn get_autopilot(state: State<'_, AppState>) -> Result<AutopilotView, String> {
    let me = lock(&state.settings).me.clone();
    let start_at_sign_in = keep_awake::starts_at_sign_in();
    let Some((api, _)) = state.api() else {
        let report = lock(&state.autopilot_report).clone();
        return Ok(AutopilotView {
            status: if state.is_sample() { "sample" } else { "starting" },
            autopilot: None,
            start_at_sign_in,
            me,
            report,
            sleep: None,
        });
    };
    let (status, autopilot) = match api.autopilot().await {
        Ok(a) => ("live", Some(a)),
        Err(e) if e == "too old" => ("too_old", None),
        Err(e) => return Err(e),
    };
    lock(&state.autopilot).clone_from(&autopilot);
    let sleep = state.refresh_sleep().await;
    let report = lock(&state.autopilot_report).clone();
    Ok(AutopilotView {
        status,
        autopilot,
        start_at_sign_in,
        me,
        report,
        sleep,
    })
}

/// Turns Autopilot on (with `settings`: everyMins, until, maxTasksPerDay, maxCostPerDayUsd,
/// onlyLabel) or off. Whose tasks: your name in Settings → You. Turning it off keeps its report
/// for Today.
#[tauri::command]
async fn set_autopilot(
    app: AppHandle,
    state: State<'_, AppState>,
    on: bool,
    settings: Option<serde_json::Value>,
    stop_current: Option<bool>,
    start_at_sign_in: Option<bool>,
) -> Result<AutopilotView, String> {
    let (api, _) = state
        .api()
        .ok_or("Autopilot needs Ronin running. It starts when Ronin is installed and set up.")?;
    let by = state.actor();
    let mut body = serde_json::json!({});
    if on {
        let me = lock(&state.settings).me.clone();
        let Some(me) = me else {
            return Err(
                "Put your name in the trackers in Settings → You first, so Autopilot takes only your tasks.".into(),
            );
        };
        let s = settings.unwrap_or_default();
        let field = |k: &str| s.get(k).cloned().filter(|v| !v.is_null());
        body["assignee"] = serde_json::json!(me);
        for (from, to) in [
            ("everyMins", "every_mins"),
            ("maxTasksPerDay", "max_tasks_per_day"),
            ("maxCostPerDayUsd", "max_cost_per_day_usd"),
            ("onlyLabel", "only_label"),
            ("hours", "hours"),
            ("weekdaysOnly", "weekdays_only"),
        ] {
            if let Some(v) = field(from) {
                body[to] = v;
            }
        }
        // `until`: a local date (`YYYY-MM-DD`) and time (`HH:MM`), or nothing.
        if let Some(day) = field("untilDay").and_then(|v| v.as_str().map(str::to_string)) {
            let time = field("untilTime")
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_else(|| "18:00".into());
            body["until"] = serde_json::json!(schedule::pick(&day, &time, Local::now())?);
        } else if s.get("untilDay").is_none() {
            // "Carry on" after a pause sends no settings: keep the end date it had.
            let until = lock(&state.autopilot)
                .as_ref()
                .map(|a| a["settings"]["until"].clone())
                .filter(|u| !u.is_null());
            if let Some(until) = until {
                body["until"] = until;
            }
        }
    } else {
        body["stop_current"] = serde_json::json!(stop_current.unwrap_or(false));
    }
    let status = api.set_autopilot(on, &by, body).await.map_err(|e| {
        if e == "too old" {
            "This copy of Ronin is too old for Autopilot. Update Ronin.".to_string()
        } else {
            e
        }
    })?;
    if let Some(want) = start_at_sign_in.filter(|_| on)
        && want != keep_awake::starts_at_sign_in()
        && let Err(e) = keep_awake::set_start_at_sign_in(want)
    {
        *lock(&state.note) = Some(e);
    }
    if on {
        *lock(&state.autopilot_report) = None;
    } else {
        *lock(&state.autopilot_report) = status.get("report").cloned();
    }
    lock(&state.autopilot).replace(status.clone());
    let _ = app.emit("ronin-changed", ());
    let sleep = state.refresh_sleep().await;
    let report = lock(&state.autopilot_report).clone();
    let me = lock(&state.settings).me.clone();
    tray_status(&app);
    Ok(AutopilotView {
        status: "live",
        autopilot: Some(status),
        start_at_sign_in: keep_awake::starts_at_sign_in(),
        me,
        report,
        sleep,
    })
}

#[tauri::command]
fn dismiss_autopilot_report(state: State<'_, AppState>) {
    *lock(&state.autopilot_report) = None;
}

// ---- Sleep -------------------------------------------------------------------------------------

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SleepView {
    /// `live`, `sample`, `starting` or `too_old`.
    status: &'static str,
    sleep: Option<serde_json::Value>,
    /// Autopilot is on: it waits while Ronin sleeps.
    autopilot_on: bool,
    /// Ronin is working on a task now.
    working: bool,
}

async fn sleep_view(state: &AppState) -> Result<SleepView, String> {
    let Some((api, _)) = state.api() else {
        return Ok(SleepView {
            status: if state.is_sample() { "sample" } else { "starting" },
            sleep: None,
            autopilot_on: false,
            working: false,
        });
    };
    let sleep = match api.sleep().await {
        Ok(s) => Some(s),
        Err(e) if e == "too old" => {
            return Ok(SleepView {
                status: "too_old",
                sleep: None,
                autopilot_on: false,
                working: false,
            });
        }
        Err(e) => return Err(e),
    };
    lock(&state.sleep).clone_from(&sleep);
    state.refresh_autopilot().await;
    let working = api
        .runs()
        .await
        .map(|runs| runs.iter().any(|r| r.state.is_active()))
        .unwrap_or(false);
    Ok(SleepView {
        status: "live",
        sleep,
        autopilot_on: state.autopilot_on(),
        working,
    })
}

#[tauri::command]
async fn get_sleep(state: State<'_, AppState>) -> Result<SleepView, String> {
    sleep_view(&state).await
}

/// Puts Ronin to sleep until `day` (`today`, `tomorrow` or `YYYY-MM-DD`) at `time` (`HH:MM`), or
/// until woken when no day is given; or wakes it (`asleep: false`).
#[tauri::command]
async fn set_sleep(
    app: AppHandle,
    state: State<'_, AppState>,
    asleep: bool,
    day: Option<String>,
    time: Option<String>,
    stop_current: Option<bool>,
) -> Result<SleepView, String> {
    let (api, _) = state
        .api()
        .ok_or("Sleep needs Ronin running. It starts when Ronin is installed and set up.")?;
    let until = match day.filter(|d| !d.is_empty()).filter(|_| asleep) {
        Some(day) => Some(schedule::pick(&day, time.as_deref().unwrap_or("09:00"), Local::now())?),
        None => None,
    };
    api.set_sleep(asleep, &state.actor(), until, stop_current.unwrap_or(false))
        .await
        .map_err(|e| {
            if e == "too old" {
                "This copy of Ronin is too old for sleep. Update Ronin.".to_string()
            } else {
                e
            }
        })?;
    let view = sleep_view(&state).await?;
    tray_status(&app);
    let _ = app.emit("ronin-changed", ());
    Ok(view)
}

/// The tray icon says whether Ronin is asleep, on Autopilot, or simply running.
fn tray_status(app: &AppHandle) {
    let state = app.state::<AppState>();
    let text = if state.asleep() {
        let until = lock(&state.sleep)
            .as_ref()
            .and_then(|s| s["until"].as_str().map(str::to_string))
            .and_then(|u| DateTime::parse_from_rfc3339(&u).ok())
            .map(|u| u.with_timezone(&Local).format(" until %a %H:%M").to_string())
            .unwrap_or_default();
        format!("Ronin is asleep{until}: nothing starts until it wakes")
    } else if state.autopilot_on() {
        "Ronin: Autopilot is on, working through your tasks".to_string()
    } else {
        "Ronin keeps working while this window is closed".to_string()
    };
    if let Some(tray) = app.tray_by_id("ronin") {
        let _ = tray.set_tooltip(Some(text.as_str()));
    }
}

#[tauri::command]
fn set_start_at_sign_in(on: bool) -> Result<bool, String> {
    keep_awake::set_start_at_sign_in(on)?;
    Ok(keep_awake::starts_at_sign_in())
}

/// While Autopilot is on and Ronin awake: keeps the computer awake (every 30 seconds). Says on
/// the tray icon whether Ronin is asleep or on Autopilot. Asks the engine every minute, so it also
/// notices `ronin autopilot on` or `ronin sleep` from a terminal, and a wake-up at its set time.
async fn autopilot_watch(app: AppHandle) {
    let mut asked = std::time::Instant::now() - Duration::from_secs(120);
    let mut was = (false, false);
    loop {
        tokio::time::sleep(Duration::from_secs(30)).await;
        let state = app.state::<AppState>();
        if asked.elapsed() >= Duration::from_secs(60) {
            asked = std::time::Instant::now();
            tokio::join!(state.refresh_autopilot(), state.refresh_sleep());
        }
        let now = (state.autopilot_on(), state.asleep());
        if now.0 && !now.1 {
            keep_awake::nudge();
        }
        if now != was {
            was = now;
            tray_status(&app);
            let _ = app.emit("ronin-changed", ());
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DailyView {
    on: bool,
    times: Vec<String>,
    weekdays_only: bool,
    /// The next start time, as a person says it.
    next: Option<String>,
}

fn daily_view(daily: &Daily) -> DailyView {
    let now = Local::now();
    DailyView {
        on: daily.on,
        times: daily.times.clone(),
        weekdays_only: daily.weekdays_only,
        next: daily.next(now).map(|at| schedule::when(at, now)),
    }
}

#[tauri::command]
fn get_daily(state: State<'_, AppState>) -> DailyView {
    daily_view(&lock(&state.settings).daily)
}

/// Saves the daily start times. Turning them on never acts on a time already past today.
#[tauri::command]
fn save_daily(
    state: State<'_, AppState>,
    on: bool,
    times: Vec<String>,
    weekdays_only: bool,
) -> Result<DailyView, String> {
    let times = Daily::tidy(&times);
    if on && times.is_empty() {
        return Err("Add at least one time, like 11:00.".into());
    }
    let shown = {
        let mut s = lock(&state.settings);
        if on && !s.daily.on {
            s.last_daily = Some(Utc::now());
        }
        s.daily = Daily {
            on,
            times,
            weekdays_only,
        };
        daily_view(&s.daily)
    };
    state.save_settings();
    Ok(shown)
}

/// Posts a reply Ronin wrote: approves this exact text under the operator's name, then sends it.
#[tauri::command]
async fn post_reply(state: State<'_, AppState>, draft_id: String) -> Result<View, String> {
    if let Some((api, _)) = state.api() {
        api.approve_and_send(&draft_id, &state.actor()).await?;
    } else if let Source::Sample { sample, .. } = &mut *lock(&state.source) {
        sample.post(&draft_id);
    }
    view(&state).await
}

#[tauri::command]
async fn try_again(state: State<'_, AppState>, run_id: String, retry: bool, item: Item) -> Result<View, String> {
    match state.api() {
        Some((api, _)) if retry => {
            api.requeue(&run_id).await?;
        }
        _ => state.start_task(&item.key, item.tracker, item.mode).await?,
    }
    view(&state).await
}

// ---- Task --------------------------------------------------------------------------------------

/// The task as the tracker has it: from the engine's store, or the samples.
async fn find_task(state: &AppState, key: &str, tracker: TrackerKind) -> Result<ronin_core::task::Task, String> {
    if let Some((api, _)) = state.api() {
        return api
            .tasks()
            .await?
            .into_iter()
            .find(|t| t.external.key == key && t.external.tracker == tracker)
            .ok_or_else(|| format!("Ronin doesn't know the task {key} yet. Press Get tasks on Today."));
    }
    match &*lock(&state.source) {
        Source::Sample { sample, .. } => sample
            .task(key)
            .cloned()
            .ok_or_else(|| format!("No sample task {key}.")),
        _ => Err("Ronin is still starting.".into()),
    }
}

async fn timeline_of(
    state: &AppState,
    task: &ronin_core::task::Task,
) -> Result<ronin_core::timeline::TaskTimeline, String> {
    if let Some((api, _)) = state.api() {
        return match api.timeline(&task.external.key).await {
            Ok(t) => Ok(t),
            // A task no run has touched has no timeline yet.
            Err(_) => Ok(empty_timeline(task)),
        };
    }
    match &*lock(&state.source) {
        Source::Sample { sample, .. } => Ok(sample.timeline(task, Utc::now())),
        _ => Err("Ronin is still starting.".into()),
    }
}

fn empty_timeline(task: &ronin_core::task::Task) -> ronin_core::timeline::TaskTimeline {
    ronin_core::timeline::TaskTimeline {
        task: ronin_core::timeline::TaskRef::from(task),
        outcome: ronin_core::timeline::Outcome::NotStarted,
        started_at: None,
        finished_at: None,
        elapsed_ms: None,
        working_ms: 0,
        cost: ronin_core::budget::Usd::default(),
        runs: Vec::new(),
        events: Vec::new(),
    }
}

#[tauri::command]
async fn get_task(state: State<'_, AppState>, key: String, tracker: TrackerKind) -> Result<TaskView, String> {
    let task = find_task(&state, &key, tracker).await?;
    let timeline = timeline_of(&state, &task).await?;
    Ok(screens::task_view(&task, &timeline, Utc::now()))
}

/// Stop: cancels the run. Ronin keeps what it did on the branch; nothing reaches the project.
#[tauri::command]
async fn stop_task(
    state: State<'_, AppState>,
    key: String,
    tracker: TrackerKind,
    run_id: Option<String>,
) -> Result<TaskView, String> {
    if let Some((api, _)) = state.api() {
        if let Some(id) = run_id {
            api.cancel(&id).await?;
        }
    } else if let Source::Sample { sample, .. } = &mut *lock(&state.source) {
        sample.cancel(&key);
    }
    get_task(state, key, tracker).await
}

/// "That's not what the task means": stops the run and starts again with the operator's words.
#[tauri::command]
async fn redirect(
    state: State<'_, AppState>,
    item: Item,
    run_id: Option<String>,
    note: String,
) -> Result<TaskView, String> {
    let note = note.trim().to_string();
    if note.is_empty() {
        return Err("Say what the task means, in a sentence or two.".into());
    }
    if let (Some((api, _)), Some(id)) = (state.api(), run_id.as_deref()) {
        // A run that already finished can't be cancelled; that's fine.
        let _ = api.cancel(id).await;
    }
    state
        .start_with(&item.key, item.tracker, item.mode, Some(&note))
        .await?;
    get_task(state, item.key, item.tracker).await
}

// ---- Review ------------------------------------------------------------------------------------

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ReviewView {
    status: &'static str,
    note: Option<String>,
    me: String,
    waiting: Vec<Package>,
    approved: Vec<Package>,
}

async fn review_view(state: &AppState) -> Result<ReviewView, String> {
    let now = Utc::now();
    let mut packages = Vec::new();
    let status = if let Some((api, _)) = state.api() {
        let (rows, tasks) = tokio::try_join!(api.history(None, Some("pr_open")), api.tasks())?;
        for row in rows {
            let timeline = api.timeline(&row.task.key).await?;
            let task = tasks.iter().find(|t| t.external.key == row.task.key);
            packages.extend(screens::package(task, &timeline, now));
        }
        "live"
    } else {
        match &*lock(&state.source) {
            Source::Sample { sample, .. } => {
                let (tasks, _, _) = sample.snapshot();
                packages.extend(
                    tasks
                        .iter()
                        .filter_map(|t| screens::package(Some(t), &sample.timeline(t, now), now)),
                );
                "sample"
            }
            _ => "starting",
        }
    };
    screens::order_packages(&mut packages);
    let (approved, waiting) = packages.into_iter().partition(|p| p.pr_state == "open");
    Ok(ReviewView {
        status,
        note: lock(&state.note).clone(),
        me: state.actor(),
        waiting,
        approved,
    })
}

#[tauri::command]
async fn get_review(state: State<'_, AppState>) -> Result<ReviewView, String> {
    review_view(&state).await
}

/// The reviewer approves: the draft PR is marked ready for review under their name. Ronin
/// never merges; that stays on the code host.
#[tauri::command]
async fn approve(state: State<'_, AppState>, pr_url: String) -> Result<ReviewView, String> {
    if let Some((api, _)) = state.api() {
        api.mark_ready(&pr_url, &state.actor()).await?;
    } else if let Source::Sample { sample, .. } = &mut *lock(&state.source) {
        sample.approve(&pr_url);
    }
    review_view(&state).await
}

/// Send back: Ronin works on the task again with the reviewer's note.
#[tauri::command]
async fn send_back(state: State<'_, AppState>, item: Item, note: String) -> Result<ReviewView, String> {
    let note = note.trim();
    if note.is_empty() {
        return Err("Tell Ronin what to change, in a sentence or two.".into());
    }
    let ask = format!("The reviewer sent this back: {note}");
    state.start_with(&item.key, item.tracker, item.mode, Some(&ask)).await?;
    review_view(&state).await
}

// ---- History -----------------------------------------------------------------------------------

#[tauri::command]
async fn get_history(
    state: State<'_, AppState>,
    q: Option<String>,
    outcome: Option<String>,
) -> Result<Vec<HistoryRow>, String> {
    let now = Utc::now();
    if let Some((api, _)) = state.api() {
        let rows = api.history(q.as_deref(), outcome.as_deref()).await?;
        return Ok(screens::history_rows(&rows, now));
    }
    let rows = match &*lock(&state.source) {
        Source::Sample { sample, .. } => sample.history(now),
        _ => Vec::new(),
    };
    let q = q.map(|q| q.trim().to_lowercase()).filter(|q| !q.is_empty());
    let rows: Vec<_> = rows
        .into_iter()
        .filter(|r| {
            q.as_ref()
                .is_none_or(|q| format!("{} {}", r.task.key, r.task.title).to_lowercase().contains(q))
        })
        .filter(|r| {
            outcome
                .as_deref()
                .is_none_or(|o| o.is_empty() || r.outcome.as_str() == o)
        })
        .collect();
    Ok(screens::history_rows(&rows, now))
}

#[tauri::command]
async fn get_timeline(state: State<'_, AppState>, key: String, tracker: TrackerKind) -> Result<TimelineView, String> {
    let now = Utc::now();
    if let Some((api, _)) = state.api() {
        return Ok(screens::timeline_view(&api.timeline(&key).await?, now));
    }
    let task = find_task(&state, &key, tracker).await?;
    Ok(screens::timeline_view(&timeline_of(&state, &task).await?, now))
}

/// Ronin's audit log checked end to end: `{"ok": true, "entries": N}`.
#[tauri::command]
async fn verify_audit(state: State<'_, AppState>) -> Result<serde_json::Value, String> {
    match state.api() {
        Some((api, _)) => api.audit_verify().await,
        None => Ok(serde_json::json!({ "ok": true, "entries": 0, "sample": true })),
    }
}

/// Opens a web page in the default browser. Only https links, from Ronin's own data.
#[tauri::command]
fn open_url(state: State<'_, AppState>, url: String) -> Result<(), String> {
    if state.is_sample() {
        return Err("This is a sample task: there's no real page to open.".into());
    }
    let ok = url.starts_with("https://") && !url.chars().any(|c| c.is_whitespace() || c == '"' || c.is_control());
    if !ok {
        return Err("That link can't be opened from here.".into());
    }
    let mut cmd = if cfg!(windows) {
        let mut c = std::process::Command::new("rundll32");
        c.args(["url.dll,FileProtocolHandler", &url]);
        c
    } else if cfg!(target_os = "macos") {
        let mut c = std::process::Command::new("open");
        c.arg(&url);
        c
    } else {
        let mut c = std::process::Command::new("xdg-open");
        c.arg(&url);
        c
    };
    cmd.spawn()
        .map(|_| ())
        .map_err(|e| format!("couldn't open the browser ({e})"))
}

// ---- Settings and Setup ------------------------------------------------------------------------

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SettingsView {
    status: &'static str,
    me: Option<String>,
    role: Option<String>,
    connections: Option<Connections>,
    why: Option<String>,
}

#[tauri::command]
async fn get_settings(state: State<'_, AppState>) -> Result<SettingsView, String> {
    let (me, role) = {
        let s = lock(&state.settings);
        (s.me.clone(), s.role.clone())
    };
    let Some(exe) = state.exe() else {
        let sample = state.is_sample();
        return Ok(SettingsView {
            status: if sample { "sample" } else { "starting" },
            me,
            role,
            connections: sample
                .then(|| connections::connections(&connections::sample_status(), &connections::sample_found())),
            why: sample.then(|| "Sample settings: Ronin isn't running, so nothing here changes.".into()),
        });
    };
    let (status, found) = tokio::join!(connections::status(&exe), connections::detect(&exe));
    let (connections, why) = match (status, found) {
        (Ok(s), Ok(f)) => (Some(connections::connections(&s, &f)), None),
        (Err(e), _) | (_, Err(e)) => (None, Some(e)),
    };
    Ok(SettingsView {
        status: "live",
        me,
        role,
        connections,
        why,
    })
}

/// Restarts the engine so it reads a changed config or a new secret.
fn restart(app: &AppHandle) {
    let state = app.state::<AppState>();
    if let Some(mut child) = lock(&state.engine).take() {
        let _ = child.start_kill();
    }
    *lock(&state.source) = Source::Starting;
    tauri::async_runtime::spawn(boot(app.clone()));
}

fn live_exe(state: &AppState) -> Result<PathBuf, String> {
    if state.is_sample() {
        return Err("Sample settings: nothing changes until Ronin is installed.".into());
    }
    state
        .exe()
        .ok_or_else(|| "Ronin is still starting. Try again in a moment.".into())
}

#[tauri::command]
async fn set_secret(app: AppHandle, state: State<'_, AppState>, name: String, value: String) -> Result<(), String> {
    let exe = live_exe(&state)?;
    connections::set_secret(&exe, &name, &value).await?;
    restart(&app);
    Ok(())
}

#[tauri::command]
async fn set_part(app: AppHandle, state: State<'_, AppState>, part: String, on: bool) -> Result<(), String> {
    let exe = live_exe(&state)?;
    connections::set_part(&exe, &part, on).await?;
    restart(&app);
    Ok(())
}

#[tauri::command]
fn sign_in(state: State<'_, AppState>, which: String) -> Result<(), String> {
    live_exe(&state)?;
    connections::sign_in(&which)
}

/// The operator's name in the trackers (only their tasks show) and their role.
#[tauri::command]
fn save_profile(state: State<'_, AppState>, me: Option<String>, role: Option<String>) -> Result<(), String> {
    {
        let mut s = lock(&state.settings);
        s.me = me.map(|m| m.trim().to_string()).filter(|m| !m.is_empty());
        s.role = role.filter(|r| r == "operator" || r == "reviewer");
    }
    state.save_settings();
    Ok(())
}

#[tauri::command]
fn get_setup(state: State<'_, AppState>) -> Result<Option<SetupView>, String> {
    Ok(match &*lock(&state.source) {
        Source::Setup { found, .. } => Some(connections::setup_view(found)),
        _ => None,
    })
}

/// Start: writes Ronin's config with what was found (`ronin setup --yes`), then starts Ronin.
#[tauri::command]
async fn finish_setup(
    app: AppHandle,
    state: State<'_, AppState>,
    me: Option<String>,
    role: Option<String>,
) -> Result<(), String> {
    save_profile(state.clone(), me, role)?;
    let exe = match &*lock(&state.source) {
        Source::Setup { exe, .. } => exe.clone(),
        _ => return Ok(()),
    };
    match exe {
        Some(exe) => {
            connections::run_setup(&exe).await?;
            restart(&app);
        }
        None => {
            *lock(&state.source) = Source::Sample {
                sample: Box::new(Sample::new()),
                why: "Sample tasks after the sample Setup. Nothing here reaches GitHub.".into(),
            };
        }
    }
    Ok(())
}

/// Finds and starts Ronin's engine; sample tasks when it isn't installed or won't start.
async fn boot(app: AppHandle) {
    let state = app.state::<AppState>();
    let forced = std::env::var("RONIN_DESKTOP_SAMPLE").is_ok_and(|v| !v.is_empty() && v != "0");
    let found = if forced { None } else { engine::find_ronin() };
    if std::env::var("RONIN_DESKTOP_SAMPLE").is_ok_and(|v| v == "setup") {
        *lock(&state.source) = Source::Setup {
            exe: None,
            found: Box::new(connections::sample_found()),
        };
        return;
    }
    let Some(exe) = found else {
        let why = if forced {
            "Sample tasks (RONIN_DESKTOP_SAMPLE is set). Nothing here reaches GitHub."
        } else {
            "Ronin isn't installed on this computer yet, so these are sample tasks. Nothing here reaches GitHub."
        };
        *lock(&state.source) = Source::Sample {
            sample: Box::new(Sample::new()),
            why: why.into(),
        };
        return;
    };
    let has_config = engine::config_dir().is_some_and(|d| d.join("config.toml").is_file());
    if !has_config {
        let found = connections::detect(&exe).await;
        if let Err(e) = &found {
            *lock(&state.note) = Some(e.clone());
        }
        *lock(&state.source) = Source::Setup {
            exe: Some(exe),
            found: Box::new(found.unwrap_or_default()),
        };
        return;
    }
    match engine::start(&exe).await {
        Ok(engine) => {
            *lock(&state.engine) = Some(engine.child);
            *lock(&state.source) = Source::Live {
                api: engine.api,
                exe: engine.exe.clone(),
            };
            let _ = app.emit("ronin-changed", ());
            let me = lock(&state.settings).me.clone();
            *lock(&state.fetching) = true;
            let result = engine::pull(&engine.exe, me.as_deref()).await;
            *lock(&state.fetching) = false;
            *lock(&state.note) = result.err();
            let _ = app.emit("ronin-changed", ());
        }
        Err(why) => {
            let why = format!(
                "{why} These are sample tasks until it’s fixed; the details are in {}.",
                engine::log_path().display()
            );
            *lock(&state.source) = Source::Sample {
                sample: Box::new(Sample::new()),
                why,
            };
        }
    }
}

/// Plans kept in `desktop.json`, every 20 seconds: with Ronin running they move into its queue
/// with their start time (plans from older versions of this app, or made while it started);
/// sample plans start when their time comes.
async fn run_plans(app: AppHandle) {
    loop {
        tokio::time::sleep(Duration::from_secs(20)).await;
        let state = app.state::<AppState>();
        let live = match &*lock(&state.source) {
            Source::Live { .. } => true,
            Source::Sample { .. } => false,
            Source::Starting | Source::Setup { .. } => continue,
        };
        let now = Utc::now();
        let due = if live {
            std::mem::take(&mut lock(&state.settings).planned)
        } else {
            lock(&state.settings).take_due(now)
        };
        if due.is_empty() {
            continue;
        }
        state.save_settings();
        for p in due {
            let start_at = Some(p.at).filter(|at| live && *at > now);
            if let Err(e) = state.queue(&p.key, p.tracker, p.mode, None, start_at).await {
                *lock(&state.note) = Some(format!("“{}” was planned but didn’t start: {e}", p.title));
            }
        }
        let _ = app.emit("ronin-changed", ());
    }
}

/// Daily start times: every 30 seconds, is one due? Then fetch tasks and start the next ready one
/// of yours, unless Ronin is still busy with one (it waits for the next time then).
async fn daily_starts(app: AppHandle) {
    loop {
        tokio::time::sleep(Duration::from_secs(30)).await;
        let state = app.state::<AppState>();
        if state.api().is_none() || state.autopilot_on() {
            continue;
        }
        let due = {
            let s = lock(&state.settings);
            s.daily.due(s.last_daily, Local::now())
        };
        let Some(at) = due else { continue };
        lock(&state.settings).last_daily = Some(at);
        state.save_settings();
        // Asleep: the time passes without a start, and isn't made up after waking.
        if state.asleep() {
            continue;
        }
        let said = match start_next(&state).await {
            Ok(Some(title)) => Some(format!(
                "Started “{title}” at {} (one of your daily start times).",
                today::local_time(at)
            )),
            Ok(None) => None,
            Err(e) => Some(format!("Your {} start didn’t happen: {e}", today::local_time(at))),
        };
        if said.is_some() {
            *lock(&state.note) = said;
        }
        let _ = app.emit("ronin-changed", ());
    }
}

/// Starts the next ready task assigned to you. `None`: nothing ready, or Ronin is still on one.
async fn start_next(state: &AppState) -> Result<Option<String>, String> {
    if let Some((_, exe)) = state.api() {
        let me = lock(&state.settings).me.clone();
        *lock(&state.fetching) = true;
        let fetched = engine::pull(&exe, me.as_deref()).await;
        *lock(&state.fetching) = false;
        if let Err(e) = fetched {
            *lock(&state.note) = Some(e);
        }
    }
    let Some(today) = view(state).await?.today else {
        return Ok(None);
    };
    if !today.working.is_empty() || today.tasks.iter().any(|c| c.state == "queued") {
        return Ok(None);
    }
    let Some(card) = today.tasks.iter().find(|c| c.state == "ready" && c.project.is_some()) else {
        return Ok(None);
    };
    state.start_task(&card.key, card.tracker, card.mode).await?;
    Ok(Some(card.title.clone()))
}

/// Follows Ronin's change events and passes them to the window (`ronin-changed`, and
/// `ronin-alive` for each keep-alive), so screens redraw when something happens instead of
/// asking every few seconds. Reconnects after a dropped connection or an engine restart.
async fn follow_events(app: AppHandle) {
    loop {
        let api = app.state::<AppState>().api().map(|(api, _)| api);
        let Some(api) = api else {
            tokio::time::sleep(Duration::from_secs(2)).await;
            continue;
        };
        let window = app.clone();
        let followed = api
            .follow(move |changed| {
                let _ = window.emit(if changed { "ronin-changed" } else { "ronin-alive" }, ());
            })
            .await;
        if matches!(&followed, Err(e) if e == "too old") {
            // No events from this engine: the window keeps asking on its own until it changes.
            while app
                .state::<AppState>()
                .api()
                .is_some_and(|(a, _)| a.base() == api.base())
            {
                tokio::time::sleep(Duration::from_secs(10)).await;
            }
        } else {
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }
}

/// Starts the engine again if it stops on its own (a crash, or killed from Task Manager): after
/// 2 seconds, then 4, 8… up to a minute while it keeps stopping. Runs it had queued stay queued;
/// a run cut off mid-way is picked up again when it starts.
async fn watch_engine(app: AppHandle) {
    let mut failures: u32 = 0;
    let mut since = std::time::Instant::now();
    loop {
        tokio::time::sleep(Duration::from_secs(5)).await;
        let state = app.state::<AppState>();
        let stopped = lock(&state.engine)
            .as_mut()
            .and_then(|child| child.try_wait().ok().flatten());
        let Some(status) = stopped else {
            if since.elapsed() > Duration::from_secs(600) {
                failures = 0;
            }
            continue;
        };
        lock(&state.engine).take();
        failures += 1;
        let wait = Duration::from_secs((1u64 << failures.min(6)).min(60));
        *lock(&state.note) = Some(format!(
            "Ronin’s engine stopped ({status}). Starting it again in {} s; queued tasks are safe. Details: {}",
            wait.as_secs(),
            engine::previous_log_path().display()
        ));
        *lock(&state.source) = Source::Starting;
        let _ = app.emit("ronin-changed", ());
        tokio::time::sleep(wait).await;
        since = std::time::Instant::now();
        boot(app.clone()).await;
    }
}

fn show_main(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

fn tray(app: &tauri::App) -> tauri::Result<()> {
    let open = MenuItem::with_id(app, "open", "Open Ronin", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Quit Ronin", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&open, &quit])?;
    let mut builder = TrayIconBuilder::with_id("ronin")
        .tooltip("Ronin keeps working while this window is closed")
        .menu(&menu)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "open" => show_main(app),
            "quit" => app.exit(0),
            _ => {}
        });
    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }
    builder.build(app)?;
    Ok(())
}

/// `ronin-desktop --print <screen>` (`today`, `review`, `history`, `settings`; `--print-today` is
/// `--print today`): starts the engine, prints what that screen would show as JSON, and stops.
/// For checking a setup without opening the window. Only reads: nothing is started or sent.
fn print_screen(screen: &str) -> Result<(), String> {
    let runtime = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    runtime.block_on(async {
        let state = AppState::new();
        let exe = engine::find_ronin().ok_or("Ronin isn't installed on this computer.")?;
        if screen == "settings" {
            let (status, found) = tokio::join!(connections::status(&exe), connections::detect(&exe));
            let shown = connections::connections(&status?, &found?);
            println!("{}", serde_json::to_string_pretty(&shown).map_err(|e| e.to_string())?);
            return Ok(());
        }
        let mut engine = engine::start(&exe).await?;
        if screen == "today" {
            let me = lock(&state.settings).me.clone();
            *lock(&state.note) = engine::pull(&exe, me.as_deref()).await.err();
        }
        *lock(&state.source) = Source::Live {
            api: engine.api.clone(),
            exe: exe.clone(),
        };
        let result = match screen {
            "today" => view(&state)
                .await
                .and_then(|v| serde_json::to_value(v).map_err(|e| e.to_string())),
            "review" => review_view(&state)
                .await
                .and_then(|v| serde_json::to_value(v).map_err(|e| e.to_string())),
            "history" => match engine.api.history(None, None).await {
                Ok(rows) => {
                    let mut out = serde_json::json!({ "rows": screens::history_rows(&rows, Utc::now()) });
                    if let Some(first) = rows.first() {
                        out["first"] = serde_json::to_value(screens::timeline_view(
                            &engine.api.timeline(&first.task.key).await?,
                            Utc::now(),
                        ))
                        .map_err(|e| e.to_string())?;
                    }
                    out["audit"] = engine.api.audit_verify().await?;
                    Ok(out)
                }
                Err(e) => Err(e),
            },
            other => Err(format!("no screen called {other}: today, review, history or settings")),
        };
        let _ = engine.child.start_kill();
        let _ = engine.child.wait().await;
        println!("{}", serde_json::to_string_pretty(&result?).map_err(|e| e.to_string())?);
        Ok(())
    })
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let print = match args.iter().position(|a| a == "--print" || a == "--print-today") {
        Some(i) if args[i] == "--print-today" => Some("today".to_string()),
        Some(i) => Some(args.get(i + 1).cloned().unwrap_or_else(|| "today".into())),
        None => None,
    };
    if let Some(screen) = print {
        if let Err(e) = print_screen(&screen) {
            eprintln!("{e}");
            std::process::exit(1);
        }
        return;
    }
    let app = tauri::Builder::default()
        .manage(AppState::new())
        .setup(|app| {
            tray(app)?;
            tauri::async_runtime::spawn(boot(app.handle().clone()));
            tauri::async_runtime::spawn(run_plans(app.handle().clone()));
            tauri::async_runtime::spawn(daily_starts(app.handle().clone()));
            tauri::async_runtime::spawn(follow_events(app.handle().clone()));
            tauri::async_runtime::spawn(watch_engine(app.handle().clone()));
            tauri::async_runtime::spawn(autopilot_watch(app.handle().clone()));
            // Started by Windows at sign-in: stay in the tray until someone opens the window.
            if std::env::args().any(|a| a == "--autostart")
                && let Some(window) = app.get_webview_window("main")
            {
                let _ = window.hide();
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            // Closing the window keeps Ronin in the tray, so planned tasks still start.
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_today,
            refresh,
            start,
            start_all,
            plan,
            start_now,
            spread,
            unplan,
            get_daily,
            save_daily,
            get_autopilot,
            set_autopilot,
            dismiss_autopilot_report,
            get_sleep,
            set_sleep,
            set_start_at_sign_in,
            post_reply,
            try_again,
            get_task,
            stop_task,
            redirect,
            get_review,
            approve,
            send_back,
            get_history,
            get_timeline,
            verify_audit,
            open_url,
            get_settings,
            set_secret,
            set_part,
            sign_in,
            save_profile,
            get_setup,
            finish_setup
        ])
        .build(tauri::generate_context!())
        .expect("Ronin Desktop couldn't start");
    app.run(|handle, event| {
        if let RunEvent::Exit = event
            && let Some(mut child) = lock(&handle.state::<AppState>().engine).take()
        {
            let _ = child.start_kill();
        }
    });
}
