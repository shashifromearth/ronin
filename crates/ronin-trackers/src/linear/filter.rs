//! `TaskQuery` → a Linear `IssueFilter` (GraphQL variables, never spliced into the query text).
//!
//! Statuses are pushed down as workflow state *types*, which every team shares, and matched
//! exactly after mapping (several Ronin statuses share the `started` type).

use std::collections::BTreeSet;

use chrono::SecondsFormat;
use ronin_core::task::{TaskQuery, TaskStatus};
use ronin_core::{Result, RoninError};
use serde_json::{Value, json};

/// The state types a status can come from (see `map::status_of`).
fn state_types(status: TaskStatus) -> &'static [&'static str] {
    match status {
        TaskStatus::Backlog => &["triage"],
        TaskStatus::Todo => &["backlog", "unstarted"],
        TaskStatus::Blocked => &["backlog", "unstarted", "started"],
        TaskStatus::InProgress | TaskStatus::InReview => &["started"],
        TaskStatus::Done => &["completed"],
        TaskStatus::Cancelled => &["canceled"],
    }
}

fn team_clause(team: &str) -> Value {
    json!({ "team": { "key": { "eqIgnoreCase": team } } })
}

fn combine(mut clauses: Vec<Value>) -> Option<Value> {
    match clauses.len() {
        0 => None,
        1 => clauses.pop(),
        _ => Some(json!({ "and": clauses })),
    }
}

/// `raw` is either a JSON `IssueFilter`, used verbatim, or free text matched against title and
/// description within the team. `None` means every issue the key can see.
pub fn build(query: &TaskQuery, default_team: Option<&str>) -> Result<Option<Value>> {
    let team = query
        .project
        .as_deref()
        .or(default_team)
        .map(str::trim)
        .filter(|t| !t.is_empty());
    if let Some(raw) = query.raw.as_deref().map(str::trim).filter(|r| !r.is_empty()) {
        if raw.starts_with('{') {
            let filter: Value = serde_json::from_str(raw)
                .map_err(|e| RoninError::invalid_input(format!("linear: raw filter is not valid JSON: {e}")))?;
            return Ok(Some(filter));
        }
        let mut clauses: Vec<Value> = team.map(team_clause).into_iter().collect();
        clauses.push(json!({ "or": [
            { "title": { "containsIgnoreCase": raw } },
            { "description": { "containsIgnoreCase": raw } },
        ] }));
        return Ok(combine(clauses));
    }

    let mut clauses: Vec<Value> = team.map(team_clause).into_iter().collect();
    if let Some(assignee) = query.assignee.as_deref().map(str::trim).filter(|a| !a.is_empty()) {
        let clause = match assignee.to_ascii_lowercase().as_str() {
            "me" | "@me" => json!({ "isMe": { "eq": true } }),
            "unassigned" | "none" => json!({ "null": true }),
            _ if assignee.contains('@') => json!({ "email": { "eqIgnoreCase": assignee } }),
            _ => json!({ "or": [
                { "name": { "eqIgnoreCase": assignee } },
                { "displayName": { "eqIgnoreCase": assignee } },
            ] }),
        };
        clauses.push(json!({ "assignee": clause }));
    }
    for label in query.labels.iter().map(|l| l.trim()).filter(|l| !l.is_empty()) {
        clauses.push(json!({ "labels": { "some": { "name": { "eqIgnoreCase": label } } } }));
    }
    let types: BTreeSet<&str> = query.statuses.iter().flat_map(|s| state_types(*s)).copied().collect();
    if !types.is_empty() {
        clauses.push(json!({ "state": { "type": { "in": types.into_iter().collect::<Vec<_>>() } } }));
    }
    if let Some(since) = query.updated_since {
        clauses.push(json!({ "updatedAt": { "gte": since.to_rfc3339_opts(SecondsFormat::Millis, true) } }));
    }
    Ok(combine(clauses))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{DateTime, Utc};

    #[test]
    fn empty_query_is_unfiltered_or_team_scoped() {
        assert_eq!(build(&TaskQuery::default(), None).unwrap(), None);
        assert_eq!(
            build(&TaskQuery::default(), Some("ENG")).unwrap(),
            Some(json!({ "team": { "key": { "eqIgnoreCase": "ENG" } } }))
        );
    }

    #[test]
    fn structured_fields_become_clauses() {
        let since = DateTime::parse_from_rfc3339("2026-12-01T10:30:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let q = TaskQuery {
            project: Some("OPS".into()),
            assignee: Some("alice@example.com".into()),
            labels: vec!["backend".into()],
            statuses: vec![TaskStatus::Todo, TaskStatus::InReview],
            updated_since: Some(since),
            ..Default::default()
        };
        assert_eq!(
            build(&q, Some("ENG")).unwrap(),
            Some(json!({ "and": [
                { "team": { "key": { "eqIgnoreCase": "OPS" } } },
                { "assignee": { "email": { "eqIgnoreCase": "alice@example.com" } } },
                { "labels": { "some": { "name": { "eqIgnoreCase": "backend" } } } },
                { "state": { "type": { "in": ["backlog", "started", "unstarted"] } } },
                { "updatedAt": { "gte": "2026-12-01T10:30:00.000Z" } },
            ] }))
        );
    }

    #[test]
    fn assignee_forms() {
        let filter = |a: &str| {
            build(
                &TaskQuery {
                    assignee: Some(a.into()),
                    ..Default::default()
                },
                None,
            )
            .unwrap()
            .unwrap()
        };
        assert_eq!(filter("me"), json!({ "assignee": { "isMe": { "eq": true } } }));
        assert_eq!(filter("none"), json!({ "assignee": { "null": true } }));
        assert_eq!(
            filter("Alice")["assignee"]["or"][1]["displayName"]["eqIgnoreCase"],
            "Alice"
        );
    }

    #[test]
    fn raw_filters_and_text() {
        let q = TaskQuery {
            raw: Some(r#"{ "priority": { "lte": 2 } }"#.into()),
            labels: vec!["ignored".into()],
            ..Default::default()
        };
        assert_eq!(
            build(&q, Some("ENG")).unwrap(),
            Some(json!({ "priority": { "lte": 2 } }))
        );
        let q = TaskQuery {
            raw: Some("{ broken".into()),
            ..Default::default()
        };
        assert!(matches!(build(&q, None), Err(RoninError::InvalidInput(_))));
        let q = TaskQuery {
            raw: Some("login crash".into()),
            ..Default::default()
        };
        let filter = build(&q, Some("ENG")).unwrap().unwrap();
        assert_eq!(filter["and"][1]["or"][0]["title"]["containsIgnoreCase"], "login crash");
    }
}
