//! `TaskQuery` → JQL.
//!
//! What JQL can express exactly is pushed down. Ronin's normalised statuses are narrowed by
//! status *category* id (locale-independent: 2 new, 4 in progress, 3 done) and matched exactly
//! after mapping. `updated_since` is sent as a relative offset (`updated >= -90m`) because JQL
//! date literals are read in the Jira user's own time zone.

use std::collections::BTreeSet;

use chrono::{DateTime, Utc};
use ronin_core::task::{TaskQuery, TaskStatus};

/// Jira Cloud rejects searches without any restriction ("unbounded JQL").
pub const DEFAULT_WINDOW_DAYS: u32 = 90;

pub fn quote(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

fn category(status: TaskStatus) -> u8 {
    match status {
        TaskStatus::Backlog | TaskStatus::Todo => 2,
        TaskStatus::InProgress | TaskStatus::InReview | TaskStatus::Blocked => 4,
        TaskStatus::Done | TaskStatus::Cancelled => 3,
    }
}

pub fn build(query: &TaskQuery, default_project: Option<&str>, window_days: u32, now: DateTime<Utc>) -> String {
    if let Some(raw) = query.raw.as_deref().map(str::trim).filter(|r| !r.is_empty()) {
        return raw.to_string();
    }
    let mut clauses: Vec<String> = Vec::new();
    if let Some(project) = query
        .project
        .as_deref()
        .or(default_project)
        .map(str::trim)
        .filter(|p| !p.is_empty())
    {
        clauses.push(format!("project = {}", quote(project)));
    }
    if let Some(assignee) = query.assignee.as_deref().map(str::trim).filter(|a| !a.is_empty()) {
        // Jira Cloud matches users by accountId only; "me" is the token's own user.
        let value = match assignee.to_ascii_lowercase().as_str() {
            "me" | "currentuser()" => "currentUser()".to_string(),
            "unassigned" | "none" => "EMPTY".to_string(),
            _ => quote(assignee),
        };
        clauses.push(format!("assignee = {value}"));
    }
    if !query.labels.is_empty() {
        let labels: Vec<String> = query.labels.iter().map(|l| quote(l)).collect();
        clauses.push(format!("labels in ({})", labels.join(", ")));
    }
    let categories: BTreeSet<u8> = query.statuses.iter().map(|s| category(*s)).collect();
    if !categories.is_empty() && categories.len() < 3 {
        let ids: Vec<String> = categories.iter().map(u8::to_string).collect();
        clauses.push(format!("statusCategory in ({})", ids.join(", ")));
    }
    if let Some(since) = query.updated_since {
        // Rounded up plus a minute of slack; the exact cut-off is applied after mapping.
        let minutes = ((now - since).num_seconds().max(0) + 59) / 60 + 1;
        clauses.push(format!("updated >= -{minutes}m"));
    }
    if clauses.is_empty() {
        clauses.push(format!("updated >= -{}d", window_days.max(1)));
    }
    format!("{} ORDER BY updated DESC", clauses.join(" AND "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    fn at() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-04T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    #[test]
    fn raw_jql_wins() {
        let q = TaskQuery {
            raw: Some(" sprint in openSprints() ".into()),
            project: Some("X".into()),
            ..Default::default()
        };
        assert_eq!(build(&q, None, 90, at()), "sprint in openSprints()");
    }

    #[test]
    fn structured_fields_become_clauses() {
        let q = TaskQuery {
            project: Some("PROJ".into()),
            assignee: Some("me".into()),
            labels: vec!["backend".into(), "ronin".into()],
            statuses: vec![TaskStatus::Todo, TaskStatus::InReview],
            updated_since: Some(at() - Duration::seconds(3_601)),
            ..Default::default()
        };
        assert_eq!(
            build(&q, None, 90, at()),
            "project = \"PROJ\" AND assignee = currentUser() AND labels in (\"backend\", \"ronin\") \
             AND statusCategory in (2, 4) AND updated >= -62m ORDER BY updated DESC"
        );
    }

    #[test]
    fn values_are_quoted_not_spliced() {
        let q = TaskQuery {
            project: Some("X\" OR project = \"Y".into()),
            ..Default::default()
        };
        assert_eq!(
            build(&q, None, 90, at()),
            "project = \"X\\\" OR project = \\\"Y\" ORDER BY updated DESC"
        );
    }

    #[test]
    fn never_unbounded() {
        assert_eq!(
            build(&TaskQuery::default(), None, 30, at()),
            "updated >= -30d ORDER BY updated DESC"
        );
        assert_eq!(
            build(&TaskQuery::default(), Some("OPS"), 30, at()),
            "project = \"OPS\" ORDER BY updated DESC"
        );
        // All three categories is no restriction at all.
        let q = TaskQuery {
            statuses: vec![TaskStatus::Todo, TaskStatus::Blocked, TaskStatus::Done],
            ..Default::default()
        };
        assert_eq!(build(&q, None, 30, at()), "updated >= -30d ORDER BY updated DESC");
    }
}
