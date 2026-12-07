//! Sleep: Ronin does nothing until it wakes, at a set time or when someone wakes it.
//!
//! While asleep no queued run starts (planned runs wait, Autopilot waits), GitHub triggers aren't
//! polled and Ronin's PRs aren't checked. Tasks can still be queued; they start when Ronin wakes.
//! A run already working finishes, unless sleep was asked to stop it: then it goes back to the
//! queue at its next step and carries on, from where it was, after waking.
//!
//! The state is a small JSON file next to Ronin's data, read again when another process changes
//! it (`ronin sleep` in a terminal while `ronin serve` runs), so sleep holds across restarts. A
//! wake time that passed while Ronin was off wakes it as soon as it is back.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use chrono::{DateTime, Duration, Utc};
use ronin_core::audit::{Actor, AuditAction, AuditEntry};
use ronin_core::{Result, RoninError};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::Scheduler;

/// The longest sleep with a wake time; longer needs "until I wake it".
pub const MAX_SLEEP_DAYS: i64 = 90;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct State {
    asleep: bool,
    since: Option<DateTime<Utc>>,
    by: Option<String>,
    /// Wake at this time. `None`: until someone wakes it.
    until: Option<DateTime<Utc>>,
    /// Runs working when it fell asleep were sent back to the queue.
    stop_current: bool,
}

/// Where sleep stands.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SleepStatus {
    pub asleep: bool,
    pub since: Option<DateTime<Utc>>,
    pub by: Option<String>,
    pub until: Option<DateTime<Utc>>,
    pub stop_current: bool,
}

pub struct Sleep {
    path: Option<PathBuf>,
    state: Mutex<State>,
    seen: Mutex<Option<std::time::SystemTime>>,
}

fn modified(path: &Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn read(path: &Path) -> Option<State> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
}

impl Sleep {
    /// Loads the state kept at `path` (awake when there is none). `None`: kept in memory only.
    pub fn load(path: Option<PathBuf>) -> Self {
        let state = path.as_deref().and_then(read).unwrap_or_default();
        let seen = path.as_deref().and_then(modified);
        Self {
            path,
            state: Mutex::new(state),
            seen: Mutex::new(seen),
        }
    }

    fn refresh(&self) {
        let Some(path) = &self.path else { return };
        let now = modified(path);
        let mut seen = lock(&self.seen);
        if now == *seen {
            return;
        }
        if let Some(state) = read(path) {
            *lock(&self.state) = state;
        }
        *seen = now;
    }

    fn save(&self) {
        let Some(path) = &self.path else { return };
        let result = serde_json::to_vec_pretty(&*lock(&self.state))
            .map_err(std::io::Error::other)
            .and_then(|bytes| {
                if let Some(dir) = path.parent() {
                    std::fs::create_dir_all(dir)?;
                }
                let tmp = path.with_extension("json.tmp");
                std::fs::write(&tmp, bytes)?;
                std::fs::rename(tmp, path)
            });
        if let Err(e) = result {
            tracing::warn!(error = %e, path = %path.display(), "sleep state not saved");
        }
        *lock(&self.seen) = modified(path);
    }

    /// Asleep now? A wake time that has passed counts as awake (`wake_if_due` records it).
    pub fn is_asleep(&self) -> bool {
        self.refresh();
        let s = lock(&self.state);
        s.asleep && s.until.is_none_or(|u| u > Utc::now())
    }

    /// Asleep, and runs working when it fell asleep are to go back to the queue.
    pub(crate) fn stops_current(&self) -> bool {
        self.is_asleep() && lock(&self.state).stop_current
    }

    pub fn status(&self) -> SleepStatus {
        self.refresh();
        let s = lock(&self.state).clone();
        let asleep = s.asleep && s.until.is_none_or(|u| u > Utc::now());
        SleepStatus {
            asleep,
            since: s.since.filter(|_| asleep),
            by: s.by.filter(|_| asleep),
            until: s.until.filter(|_| asleep),
            stop_current: asleep && s.stop_current,
        }
    }

    async fn audit(scheduler: &Scheduler, actor: Actor, subject: &str, details: serde_json::Value) {
        let entry = AuditEntry::new(actor, AuditAction::SleepChanged, subject.to_string()).with_details(details);
        if let Err(e) = scheduler.services().store.append(entry).await {
            tracing::warn!(error = %e, "sleep audit entry not written");
        }
    }

    /// Puts Ronin to sleep under `by` until `until` (`None`: until woken). A run working now
    /// finishes, unless `stop_current`: then it goes back to the queue and carries on after
    /// waking. Asking again while asleep changes the wake time.
    pub async fn sleep(
        &self,
        scheduler: &Scheduler,
        until: Option<DateTime<Utc>>,
        by: &str,
        stop_current: bool,
    ) -> Result<SleepStatus> {
        let now = Utc::now();
        if let Some(u) = until {
            if u <= now {
                return Err(RoninError::invalid_input("the wake-up time has already passed"));
            }
            if u > now + Duration::days(MAX_SLEEP_DAYS) {
                return Err(RoninError::invalid_input(format!(
                    "wake up within {MAX_SLEEP_DAYS} days, or sleep until woken"
                )));
            }
        }
        self.refresh();
        {
            let mut s = lock(&self.state);
            if !(s.asleep && s.until.is_none_or(|u| u > now)) {
                s.since = Some(now);
            }
            s.asleep = true;
            s.by = Some(by.to_string());
            s.until = until;
            s.stop_current = stop_current;
        }
        self.save();
        let stopped = if stop_current {
            scheduler.rest_running()
        } else {
            Vec::new()
        };
        Self::audit(
            scheduler,
            Actor::Human { id: by.to_string() },
            "asleep",
            json!({ "until": until, "stop_current": stop_current, "stopped": stopped }),
        )
        .await;
        tracing::info!(by, ?until, stop_current, "ronin asleep");
        Ok(self.status())
    }

    /// Wakes Ronin under `by`; queued and planned runs start again.
    pub async fn wake(&self, scheduler: &Scheduler, by: &str) -> Result<SleepStatus> {
        self.refresh();
        let was = std::mem::take(&mut *lock(&self.state));
        self.save();
        if was.asleep {
            Self::audit(scheduler, Actor::Human { id: by.to_string() }, "awake", json!({})).await;
            tracing::info!(by, "ronin awake");
        }
        scheduler.nudge();
        Ok(self.status())
    }

    /// Records waking at the set time once it has passed. True when it woke just now.
    pub async fn wake_if_due(&self, scheduler: &Scheduler) -> bool {
        self.refresh();
        let due = {
            let s = lock(&self.state);
            s.asleep && s.until.is_some_and(|u| u <= Utc::now())
        };
        if !due {
            return false;
        }
        let until = std::mem::take(&mut *lock(&self.state)).until;
        self.save();
        Self::audit(scheduler, Actor::System, "awake", json!({ "woke_at": until })).await;
        tracing::info!("ronin woke at its set time");
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_passed_wake_time_counts_as_awake() {
        let sleep = Sleep::load(None);
        *lock(&sleep.state) = State {
            asleep: true,
            until: Some(Utc::now() - Duration::minutes(1)),
            ..State::default()
        };
        assert!(!sleep.is_asleep());
        assert!(!sleep.status().asleep);
        lock(&sleep.state).until = Some(Utc::now() + Duration::hours(1));
        assert!(sleep.is_asleep());
        lock(&sleep.state).until = None;
        assert!(sleep.is_asleep(), "until woken");
    }

    #[test]
    fn sleep_is_read_again_when_another_process_changes_it() {
        let dir = std::env::temp_dir().join(format!("ronin-sleep-{}", unique()));
        let path = dir.join("sleep.json");
        let engine = Sleep::load(Some(path.clone()));
        assert!(!engine.is_asleep());
        let terminal = Sleep::load(Some(path.clone()));
        lock(&terminal.state).asleep = true;
        // A different modified time, whatever the file system's clock resolution.
        std::thread::sleep(std::time::Duration::from_millis(20));
        terminal.save();
        let t = std::fs::File::options().write(true).open(&path).unwrap();
        t.set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(2))
            .unwrap();
        assert!(engine.is_asleep());
        let _ = std::fs::remove_dir_all(dir);
    }

    fn unique() -> String {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        format!("{}-{nanos}", std::process::id())
    }
}
