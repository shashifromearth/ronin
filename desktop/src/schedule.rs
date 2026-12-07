//! The desktop app's own settings, its daily start times, and the times people pick.
//!
//! Kept in `desktop.json` next to Ronin's `config.toml`. A task planned for later is a run in
//! Ronin's own queue with a start time (it survives restarts there); `planned` here holds plans
//! from the sample tasks, and from older versions of this app until Ronin takes them over.

use std::path::{Path, PathBuf};

use chrono::{DateTime, Datelike, Duration, Local, NaiveDate, NaiveTime, TimeZone, Utc, Weekday};
use ronin_core::mode::ModeKind;
use ronin_core::task::TrackerKind;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Planned {
    pub key: String,
    pub tracker: TrackerKind,
    pub title: String,
    pub mode: ModeKind,
    pub at: DateTime<Utc>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    /// Show only tasks assigned to this name. Unset: every open task Ronin pulled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub me: Option<String>,
    /// `operator` (opens on Today) or `reviewer` (opens on the reviewer's view).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default)]
    pub planned: Vec<Planned>,
    /// Start the next ready task at set times each day.
    #[serde(default)]
    pub daily: Daily,
    /// The last daily start time acted on, so one is never acted on twice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_daily: Option<DateTime<Utc>>,
}

/// Daily start times: at each, Ronin fetches tasks and starts the next one that is ready, unless
/// it is still busy with one of yours.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Daily {
    #[serde(default)]
    pub on: bool,
    /// `HH:MM`, local time, earliest first.
    #[serde(default)]
    pub times: Vec<String>,
    /// Monday to Friday only.
    #[serde(default = "yes")]
    pub weekdays_only: bool,
}

fn yes() -> bool {
    true
}

impl Default for Daily {
    fn default() -> Self {
        Self {
            on: false,
            times: vec!["11:00".into(), "13:00".into(), "15:00".into()],
            weekdays_only: true,
        }
    }
}

/// A time missed by more than this (the computer was asleep or off) is skipped, not caught up.
pub const CATCH_UP: Duration = Duration::hours(2);

impl Daily {
    /// Keeps valid `HH:MM` times, sorted, without repeats.
    pub fn tidy(times: &[String]) -> Vec<String> {
        let mut out: Vec<NaiveTime> = times
            .iter()
            .filter_map(|t| NaiveTime::parse_from_str(t.trim(), "%H:%M").ok())
            .collect();
        out.sort();
        out.dedup();
        out.into_iter().map(|t| t.format("%H:%M").to_string()).collect()
    }

    fn on_day(&self, day: NaiveDate) -> bool {
        !self.weekdays_only || !matches!(day.weekday(), Weekday::Sat | Weekday::Sun)
    }

    fn instants(&self, day: NaiveDate) -> Vec<DateTime<Utc>> {
        if !self.on_day(day) {
            return Vec::new();
        }
        self.times
            .iter()
            .filter_map(|t| NaiveTime::parse_from_str(t, "%H:%M").ok())
            .filter_map(|t| Local.from_local_datetime(&day.and_time(t)).earliest())
            .map(|at| at.with_timezone(&Utc))
            .collect()
    }

    /// The start time to act on now: the latest one that has come, after `last`, and not longer
    /// ago than [`CATCH_UP`].
    pub fn due(&self, last: Option<DateTime<Utc>>, now: DateTime<Local>) -> Option<DateTime<Utc>> {
        if !self.on {
            return None;
        }
        let today = now.date_naive();
        let now = now.with_timezone(&Utc);
        [today - Duration::days(1), today]
            .into_iter()
            .flat_map(|d| self.instants(d))
            .filter(|at| *at <= now && now - *at <= CATCH_UP && last.is_none_or(|l| *at > l))
            .max()
    }

    /// The next start time to come, within a week.
    pub fn next(&self, now: DateTime<Local>) -> Option<DateTime<Utc>> {
        if !self.on {
            return None;
        }
        let utc = now.with_timezone(&Utc);
        (0..8)
            .flat_map(|d| self.instants(now.date_naive() + Duration::days(d)))
            .find(|at| *at > utc)
    }
}

impl Settings {
    pub fn load(path: &Path) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    /// Writes through a temporary file, so a crash never leaves half a file.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp: PathBuf = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self).map_err(std::io::Error::other)?)?;
        std::fs::rename(tmp, path)
    }

    /// Plans `key` at `at`, replacing an earlier plan for the same task.
    pub fn plan(&mut self, item: Planned) {
        self.unplan(&item.key, item.tracker);
        self.planned.push(item);
        self.planned.sort_by_key(|p| p.at);
    }

    pub fn unplan(&mut self, key: &str, tracker: TrackerKind) {
        self.planned.retain(|p| !(p.key == key && p.tracker == tracker));
    }

    /// Removes and returns every plan whose time has come.
    pub fn take_due(&mut self, now: DateTime<Utc>) -> Vec<Planned> {
        let (due, later): (Vec<_>, Vec<_>) = self.planned.drain(..).partition(|p| p.at <= now);
        self.planned = later;
        due
    }
}

/// A time someone picked: `day` is `today`, `tomorrow` or `YYYY-MM-DD` (empty: the next time the
/// clock shows `hhmm`). Err: a sentence saying what is wrong.
pub fn pick(day: &str, hhmm: &str, now: DateTime<Local>) -> Result<DateTime<Utc>, String> {
    let time = NaiveTime::parse_from_str(hhmm.trim(), "%H:%M").map_err(|_| "That isn't a time like 14:30.")?;
    let date = match day.trim() {
        "" => return next_time(hhmm, now).ok_or_else(|| "That isn't a time like 14:30.".into()),
        "today" => now.date_naive(),
        "tomorrow" => now.date_naive() + Duration::days(1),
        other => NaiveDate::parse_from_str(other, "%Y-%m-%d").map_err(|_| "That isn't a date.")?,
    };
    let at = Local
        .from_local_datetime(&date.and_time(time))
        .earliest()
        .ok_or("That time doesn't exist on this computer's clock (a clock change).")?;
    if at <= now {
        return Err("That time has already passed. Pick a later one.".into());
    }
    if at > now + Duration::days(90) {
        return Err("Pick a time within the next 90 days.".into());
    }
    Ok(at.with_timezone(&Utc))
}

/// When something starts, as a person says it: `14:30` today, `tomorrow 09:00`, else
/// `Mon 14 Dec, 09:00`.
pub fn when(at: DateTime<Utc>, now: DateTime<Local>) -> String {
    let local = at.with_timezone(&Local);
    let days = (local.date_naive() - now.date_naive()).num_days();
    match days {
        0 => local.format("%H:%M").to_string(),
        1 => local.format("tomorrow %H:%M").to_string(),
        _ => local.format("%a %-d %b, %H:%M").to_string(),
    }
}

/// The next time the clock shows `hh:mm` locally: today if still ahead, else tomorrow.
pub fn next_time(hhmm: &str, now: DateTime<Local>) -> Option<DateTime<Utc>> {
    let time = NaiveTime::parse_from_str(hhmm.trim(), "%H:%M").ok()?;
    let mut day = now.date_naive();
    if day.and_time(time) <= now.naive_local() {
        day += Duration::days(1);
    }
    let local = Local.from_local_datetime(&day.and_time(time)).earliest()?;
    Some(local.with_timezone(&Utc))
}

/// Times for "spread them over the day": 11:00, 13:00, 15:00… from the next whole hour on.
pub fn spread(count: usize, now: DateTime<Local>) -> Vec<String> {
    use chrono::Timelike;
    let first = (now.hour() + 1).max(11);
    (0..count)
        .map(|i| {
            let hour = first as usize + 2 * i;
            if hour <= 21 {
                format!("{hour:02}:00")
            } else {
                "21:00".into()
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(key: &str, at: DateTime<Utc>) -> Planned {
        Planned {
            key: key.into(),
            tracker: TrackerKind::GitHub,
            title: "t".into(),
            mode: ModeKind::BugFix,
            at,
        }
    }

    #[test]
    fn a_plan_replaces_the_earlier_one_and_comes_due_once() {
        let now = Utc::now();
        let mut s = Settings::default();
        s.plan(item("a#1", now + Duration::hours(2)));
        s.plan(item("a#1", now - Duration::minutes(1)));
        s.plan(item("a#2", now + Duration::hours(1)));
        assert_eq!(s.planned.len(), 2);
        let due = s.take_due(now);
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].key, "a#1");
        assert!(s.take_due(now).is_empty(), "taken once");
        assert_eq!(s.planned.len(), 1);
    }

    #[test]
    fn a_time_already_past_today_means_tomorrow() {
        let now = Local.with_ymd_and_hms(2026, 12, 6, 14, 0, 0).unwrap();
        let later = next_time("15:30", now).unwrap().with_timezone(&Local);
        assert_eq!((later.format("%d %H:%M").to_string()), "06 15:30");
        let tomorrow = next_time("11:00", now).unwrap().with_timezone(&Local);
        assert_eq!(tomorrow.format("%d %H:%M").to_string(), "07 11:00");
        assert!(next_time("25:00", now).is_none());
    }

    #[test]
    fn picked_days_and_times_read_like_people_say_them() {
        let now = Local.with_ymd_and_hms(2026, 12, 7, 10, 0, 0).unwrap();
        let shown = |day: &str, t: &str| pick(day, t, now).map(|at| when(at, now));
        assert_eq!(shown("today", "14:30").unwrap(), "14:30");
        assert_eq!(shown("tomorrow", "09:00").unwrap(), "tomorrow 09:00");
        assert_eq!(shown("2026-12-14", "09:00").unwrap(), "Mon 14 Dec, 09:00");
        assert_eq!(shown("", "09:00").unwrap(), "tomorrow 09:00", "no day: the next 09:00");
        assert!(shown("today", "09:00").unwrap_err().contains("passed"));
        assert!(shown("2027-06-01", "09:00").unwrap_err().contains("90 days"));
        assert!(shown("today", "9 am").is_err());
    }

    #[test]
    fn daily_start_times_come_due_once_on_weekdays_and_skip_long_misses() {
        let daily = Daily {
            on: true,
            times: Daily::tidy(&["15:00".into(), "11:00".into(), "11:00".into(), "nope".into()]),
            weekdays_only: true,
        };
        assert_eq!(daily.times, vec!["11:00", "15:00"]);
        // Monday 7 December 2026.
        let at = |d: u32, h: u32, m: u32| Local.with_ymd_and_hms(2026, 12, d, h, m, 0).unwrap();
        assert_eq!(daily.due(None, at(7, 10, 59)), None);
        let first = daily.due(None, at(7, 11, 0)).unwrap();
        assert_eq!(first.with_timezone(&Local), at(7, 11, 0));
        assert_eq!(daily.due(Some(first), at(7, 11, 30)), None, "acted on once");
        assert_eq!(daily.due(Some(first), at(7, 14, 0)), None, "between times");
        assert_eq!(daily.due(None, at(7, 13, 30)), None, "11:00 was missed by too long");
        assert_eq!(daily.next(at(7, 11, 0)).unwrap().with_timezone(&Local), at(7, 15, 0));
        // Saturday: nothing; the next one is Monday's.
        assert_eq!(daily.due(None, at(12, 11, 5)), None);
        assert_eq!(daily.next(at(12, 9, 0)).unwrap().with_timezone(&Local), at(14, 11, 0));
        let off = Daily { on: false, ..daily };
        assert_eq!(off.due(None, at(7, 11, 0)), None);
        assert_eq!(off.next(at(7, 9, 0)), None);
    }

    #[test]
    fn spreading_starts_after_now_two_hours_apart() {
        let morning = Local.with_ymd_and_hms(2026, 12, 6, 9, 15, 0).unwrap();
        assert_eq!(spread(3, morning), vec!["11:00", "13:00", "15:00"]);
        let afternoon = Local.with_ymd_and_hms(2026, 12, 6, 16, 5, 0).unwrap();
        assert_eq!(spread(4, afternoon), vec!["17:00", "19:00", "21:00", "21:00"]);
    }

    #[test]
    fn settings_survive_a_save_and_load() {
        let dir = std::env::temp_dir().join(format!("ronin-desktop-test-{}", uuid::Uuid::new_v4().simple()));
        let path = dir.join("desktop.json");
        let mut s = Settings {
            me: Some("asha".into()),
            role: Some("operator".into()),
            daily: Daily {
                on: true,
                ..Daily::default()
            },
            ..Settings::default()
        };
        s.plan(item("a#1", Utc::now()));
        s.save(&path).unwrap();
        assert_eq!(Settings::load(&path), s);
        assert_eq!(Settings::load(&dir.join("missing.json")), Settings::default());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
