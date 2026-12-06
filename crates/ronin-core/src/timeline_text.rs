//! Task timelines and history as plain text: `ronin tasks timeline`, `ronin tasks history` and the MCP server.

use crate::timeline::{EventStatus, TaskHistory, TaskTimeline};
use crate::{Result, RoninError};
use chrono::{DateTime, Duration, Local, Utc};

/// `1.2s`, `3m 05s`, `2h 10m`.
pub fn fmt_ms(ms: u64) -> String {
    let secs = ms / 1_000;
    match secs {
        0..60 => format!("{:.1}s", ms as f64 / 1_000.0),
        60..3_600 => format!("{}m {:02}s", secs / 60, secs % 60),
        _ => format!("{}h {:02}m", secs / 3_600, (secs % 3_600) / 60),
    }
}

/// At most `max` characters, ending in `…` when cut.
fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        let mut s: String = text.chars().take(max.saturating_sub(1)).collect();
        s.push('…');
        s
    }
}

fn local(at: DateTime<Utc>) -> String {
    at.with_timezone(&Local).format("%Y-%m-%d %H:%M:%S").to_string()
}

fn mark(status: EventStatus) -> &'static str {
    match status {
        EventStatus::Ok => "ok  ",
        EventStatus::Failed => "FAIL",
        EventStatus::Blocked => "STOP",
        EventStatus::Running => "... ",
        EventStatus::Info => "    ",
    }
}

/// `7d`, `24h`, `30m`, `2026-11-01` or an RFC 3339 time.
pub fn parse_since(text: &str) -> Result<DateTime<Utc>> {
    let t = text.trim();
    let bad = || {
        RoninError::invalid_input(format!(
            "--since `{t}`: use 7d, 24h, 30m, 2026-11-01 or an RFC 3339 time"
        ))
    };
    if let Some((n, unit)) = t.find(|c: char| !c.is_ascii_digit()).map(|i| t.split_at(i))
        && !n.is_empty()
        && matches!(unit, "d" | "h" | "m")
    {
        let n: i64 = n.parse().map_err(|_| bad())?;
        let span = match unit {
            "d" => Duration::days(n),
            "h" => Duration::hours(n),
            _ => Duration::minutes(n),
        };
        return Ok(Utc::now() - span);
    }
    if let Ok(at) = DateTime::parse_from_rfc3339(t) {
        return Ok(at.with_timezone(&Utc));
    }
    chrono::NaiveDate::parse_from_str(t, "%Y-%m-%d")
        .ok()
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map(|d| d.and_utc())
        .ok_or_else(bad)
}

pub fn render_timeline(t: &TaskTimeline) -> String {
    let mut text = format!("{} — {}\n", t.task.key, t.task.title);
    let mut facts = vec![format!("outcome {}", t.outcome), format!("{} run(s)", t.runs.len())];
    if let Some(at) = t.started_at {
        facts.push(format!("started {}", local(at)));
    }
    if let Some(at) = t.finished_at {
        facts.push(format!("finished {}", local(at)));
    }
    if let Some(ms) = t.elapsed_ms {
        facts.push(format!("elapsed {}", fmt_ms(ms)));
    }
    facts.push(format!("working {}", fmt_ms(t.working_ms)));
    facts.push(format!("cost {}", t.cost));
    text.push_str(&facts.join(" · "));
    text.push('\n');
    if let Some(url) = &t.task.url {
        text.push_str(&format!("{url}\n"));
    }
    if t.runs.is_empty() {
        text.push_str("\nRonin has not run on this task yet.\n");
        return text;
    }
    for run in &t.runs {
        text.push_str(&format!(
            "\n== {} run {} — {}{}{} ==\n",
            run.mode,
            run.id,
            run.state,
            run.duration_ms
                .map(|ms| format!(" in {}", fmt_ms(ms)))
                .unwrap_or_default(),
            if run.dry_run { " (dry run)" } else { "" }
        ));
        if let Some(ask) = &run.ask {
            text.push_str(&format!("input: {ask}\n"));
        }
        if !run.phases.is_empty() {
            let phases: Vec<String> = run
                .phases
                .iter()
                .map(|p| format!("{} {}", p.phase, fmt_ms(p.duration_ms)))
                .collect();
            text.push_str(&format!("phases: {}\n", phases.join(" → ")));
        }
        text.push_str(&format!(
            "spend: {} · {} model call(s) · {} tokens\n",
            run.cost, run.llm_calls, run.tokens
        ));
        if let Some(pr) = &run.pr {
            let mut line = format!("PR #{} {}", pr.number, pr.state);
            if let Some(checks) = &pr.checks {
                line.push_str(&format!(", checks {checks}"));
            }
            if let Some(review) = &pr.review {
                line.push_str(&format!(", review {review}"));
            }
            text.push_str(&format!("{line} — {}\n", pr.url));
        }
        text.push('\n');
        for e in t.events.iter().filter(|e| e.run_id == run.id) {
            let took = e.duration_ms.map(|ms| format!(" ({})", fmt_ms(ms))).unwrap_or_default();
            text.push_str(&format!(
                "{}  {}  {:<10} {}{}\n",
                local(e.at),
                mark(e.status),
                e.phase.as_str(),
                e.title,
                took
            ));
            let mut more = Vec::new();
            if !e.detail.is_empty() {
                more.push(e.detail.clone());
            }
            if let Some(link) = &e.link {
                more.push(link.clone());
            }
            if e.actor != "ronin" && e.actor != "system" {
                more.push(format!("by {}", e.actor));
            }
            if !more.is_empty() {
                text.push_str(&format!("{:>35}{}\n", "", clip(&more.join(" · "), 160)));
            }
        }
        if let Some(summary) = &run.summary {
            text.push_str(&format!("output: {}\n", clip(summary, 400)));
        }
        if let Some(error) = &run.error {
            text.push_str(&format!("error: {}\n", clip(error, 400)));
        }
    }
    text
}

pub fn render_history(rows: &[TaskHistory]) -> String {
    if rows.is_empty() {
        return "No tasks match. Ronin lists a task here once it has run on it (--all shows the rest).".into();
    }
    let mut text = format!(
        "{:<12} {:<11} {:<5} {:<16} {:<19} {:>9} {:>8}  {}\n",
        "TASK", "OUTCOME", "RUNS", "LAST MODE", "LAST ACTIVITY", "WORKING", "COST", "TITLE"
    );
    for r in rows {
        text.push_str(&format!(
            "{:<12} {:<11} {:<5} {:<16} {:<19} {:>9} {:>8}  {}{}\n",
            r.task.key,
            r.outcome.as_str(),
            r.runs,
            r.latest_mode.map(|m| m.to_string()).unwrap_or_else(|| "-".into()),
            r.last_activity.map_or_else(|| "-".into(), local),
            fmt_ms(r.working_ms),
            r.cost.to_string(),
            clip(&r.task.title, 60),
            r.pr.as_ref()
                .map(|p| format!("  [PR #{} {}]", p.number, p.state))
                .unwrap_or_default()
        ));
    }
    text.push_str(&format!(
        "\n{} task(s). `ronin tasks timeline <KEY>` shows how one went.\n",
        rows.len()
    ));
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_read_at_a_glance() {
        assert_eq!(fmt_ms(1_234), "1.2s");
        assert_eq!(fmt_ms(185_000), "3m 05s");
        assert_eq!(fmt_ms(7_800_000), "2h 10m");
    }

    #[test]
    fn since_takes_spans_and_dates() {
        let week = parse_since("7d").unwrap();
        assert!((Utc::now() - week - Duration::days(7)).num_seconds().abs() < 5);
        assert_eq!(
            parse_since("2026-11-01").unwrap().to_rfc3339(),
            "2026-11-01T00:00:00+00:00"
        );
        assert!(parse_since("2026-11-01T10:00:00Z").is_ok());
        assert!(parse_since("yesterday").is_err());
        assert!(parse_since("d").is_err());
    }
}
