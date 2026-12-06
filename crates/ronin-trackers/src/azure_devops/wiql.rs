//! `TaskQuery` → WIQL.
//!
//! Work item states are process-specific (Basic, Agile, Scrum, CMMI and inherited processes all
//! differ), so a status filter is pushed down as an exclusion of the *well-known* state names
//! that cannot match, never as an inclusion list that would drop custom states. The exact filter
//! runs after mapping.

use chrono::{DateTime, SecondsFormat, Utc};
use ronin_core::task::{TaskQuery, TaskStatus};

use super::map::status_of;

/// States of the stock processes. Custom states are left for the post-filter.
const KNOWN_STATES: &[&str] = &[
    "New",
    "Proposed",
    "To Do",
    "Approved",
    "Active",
    "Committed",
    "Doing",
    "In Progress",
    "Resolved",
    "Done",
    "Closed",
    "Removed",
];

/// A WIQL string literal: single quotes doubled, so values cannot end the literal early.
pub fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

pub fn build(query: &TaskQuery, project: &str) -> String {
    if let Some(raw) = query.raw.as_deref().map(str::trim).filter(|r| !r.is_empty()) {
        return raw.to_string();
    }
    let project = query
        .project
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .unwrap_or(project);
    let mut clauses = vec![format!("[System.TeamProject] = {}", quote(project))];
    if let Some(assignee) = query.assignee.as_deref().map(str::trim).filter(|a| !a.is_empty()) {
        let value = match assignee.to_ascii_lowercase().as_str() {
            "me" | "@me" => "@Me".to_string(),
            "unassigned" | "none" => "''".to_string(),
            _ => quote(assignee),
        };
        clauses.push(format!("[System.AssignedTo] = {value}"));
    }
    for label in query.labels.iter().map(|l| l.trim()).filter(|l| !l.is_empty()) {
        clauses.push(format!("[System.Tags] CONTAINS {}", quote(label)));
    }
    if !query.statuses.is_empty() {
        let excluded: Vec<String> = KNOWN_STATES
            .iter()
            .filter(|s| !query.statuses.contains(&status_of(s)))
            .map(|s| quote(s))
            .collect();
        if !excluded.is_empty() {
            clauses.push(format!("[System.State] NOT IN ({})", excluded.join(", ")));
        }
    }
    if let Some(since) = query.updated_since {
        clauses.push(format!("[System.ChangedDate] >= {}", quote(&timestamp(since))));
    }
    format!(
        "SELECT [System.Id] FROM WorkItems WHERE {} ORDER BY [System.ChangedDate] DESC",
        clauses.join(" AND ")
    )
}

/// Sent with `timePrecision=true`; without it WIQL compares dates only.
pub fn timestamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// Every stock state a status could come from: lets tests and callers see what is pushed down.
pub fn states_for(status: TaskStatus) -> Vec<&'static str> {
    KNOWN_STATES
        .iter()
        .copied()
        .filter(|s| status_of(s) == status)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_wiql_wins() {
        let q = TaskQuery {
            raw: Some(" SELECT [System.Id] FROM WorkItems WHERE [System.Id] = 1 ".into()),
            assignee: Some("me".into()),
            ..Default::default()
        };
        assert_eq!(
            build(&q, "Fabrikam"),
            "SELECT [System.Id] FROM WorkItems WHERE [System.Id] = 1"
        );
    }

    #[test]
    fn structured_fields_become_clauses() {
        let since = DateTime::parse_from_rfc3339("2026-12-01T10:30:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let q = TaskQuery {
            assignee: Some("me".into()),
            labels: vec!["backend".into(), "ronin".into()],
            statuses: vec![TaskStatus::Todo, TaskStatus::InProgress],
            updated_since: Some(since),
            ..Default::default()
        };
        assert_eq!(
            build(&q, "Fabrikam"),
            "SELECT [System.Id] FROM WorkItems WHERE [System.TeamProject] = 'Fabrikam' \
             AND [System.AssignedTo] = @Me AND [System.Tags] CONTAINS 'backend' AND [System.Tags] CONTAINS 'ronin' \
             AND [System.State] NOT IN ('Proposed', 'Resolved', 'Done', 'Closed', 'Removed') \
             AND [System.ChangedDate] >= '2026-12-01T10:30:00Z' ORDER BY [System.ChangedDate] DESC"
        );
    }

    #[test]
    fn quotes_are_escaped_and_projects_overridable() {
        let q = TaskQuery {
            project: Some("Other".into()),
            assignee: Some("O'Brien".into()),
            labels: vec!["x' OR 1=1 OR 'y".into()],
            ..Default::default()
        };
        let wiql = build(&q, "Fabrikam");
        assert!(wiql.contains("[System.TeamProject] = 'Other'"), "{wiql}");
        assert!(wiql.contains("[System.AssignedTo] = 'O''Brien'"), "{wiql}");
        assert!(wiql.contains("CONTAINS 'x'' OR 1=1 OR ''y'"), "{wiql}");
    }

    #[test]
    fn unassigned_and_status_families() {
        let q = TaskQuery {
            assignee: Some("unassigned".into()),
            ..Default::default()
        };
        assert!(build(&q, "P").contains("[System.AssignedTo] = ''"));
        assert_eq!(states_for(TaskStatus::Cancelled), ["Removed"]);
        assert_eq!(states_for(TaskStatus::Done), ["Resolved", "Done", "Closed"]);
    }
}
