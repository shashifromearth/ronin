//! GitHub issue JSON → `Task`. GitHub has no typed kind, priority or workflow state, so those
//! come from labels (see [`crate::labels`]); the issue's own repository is `Task::repo`.

use ronin_core::repo::{RepoRef, ScmKind};
use ronin_core::task::{ExternalRef, Task, TaskKind, TaskStatus, TrackerKind, extract_acceptance_criteria};
use ronin_core::time::now;
use ronin_core::{Result, RoninError};
use serde_json::Value;

use crate::jira::{kind_of as type_kind, parse_time};
use crate::labels;

fn str_at<'a>(value: &'a Value, pointer: &str) -> Option<&'a str> {
    value.pointer(pointer).and_then(Value::as_str).filter(|s| !s.is_empty())
}

/// `closed` + `not_planned`/`duplicate` is a cancellation; an open issue's workflow comes from
/// labels. Returns the status and the wording kept in `Task::raw_status`.
pub fn status_of(state: &str, state_reason: Option<&str>, labels: &[String]) -> (TaskStatus, String) {
    if state.eq_ignore_ascii_case("closed") {
        let status = match state_reason {
            Some("not_planned" | "duplicate") => TaskStatus::Cancelled,
            _ => TaskStatus::Done,
        };
        let raw = state_reason.map_or_else(|| "closed".to_string(), |r| format!("closed ({r})"));
        return (status, raw);
    }
    match labels::status_from(labels) {
        Some((status, label)) => (status, label.to_string()),
        None => (TaskStatus::Todo, state.to_string()),
    }
}

/// Issue types (an organization feature) beat labels; an unlabelled issue is a task.
pub fn kind_of(issue_type: Option<&str>, labels: &[String]) -> TaskKind {
    issue_type
        .map(|t| type_kind(t, true))
        .or_else(|| labels::kind_of(labels))
        .unwrap_or(TaskKind::Task)
}

/// `owner/name` from `repository_url` (`https://api.github.com/repos/acme/api`, or the
/// `/api/v3/repos/…` form on Enterprise Server).
pub fn repo_of(item: &Value) -> Option<RepoRef> {
    if let Some(url) = str_at(item, "/repository_url")
        && let Some((_, rest)) = url.rsplit_once("/repos/")
        && let Some((owner, name)) = rest.trim_end_matches('/').split_once('/')
        && !owner.is_empty()
        && !name.is_empty()
        && !name.contains('/')
    {
        return Some(RepoRef::new(ScmKind::GitHub, owner, name));
    }
    let full = str_at(item, "/repository/full_name")?;
    let (owner, name) = full.split_once('/')?;
    Some(RepoRef::new(ScmKind::GitHub, owner, name))
}

fn label_names(item: &Value) -> Vec<String> {
    item.get("labels")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|l| l.as_str().or_else(|| str_at(l, "/name")))
        .map(str::to_string)
        .collect()
}

/// `fallback` is the repository the issue was listed from, for payloads without a repo url.
pub fn task(item: Value, fallback: Option<&RepoRef>) -> Result<Task> {
    let number = item
        .get("number")
        .and_then(Value::as_u64)
        .ok_or_else(|| RoninError::provider("github", "issue without a number in the response"))?;
    let repo = repo_of(&item)
        .or_else(|| fallback.cloned())
        .ok_or_else(|| RoninError::provider("github", format!("issue #{number} without a repository")))?;
    let key = format!("{}#{number}", repo.slug());

    let mut task = Task::new(
        ExternalRef {
            tracker: TrackerKind::GitHub,
            key,
            url: str_at(&item, "/html_url").map(str::to_string),
        },
        str_at(&item, "/title").unwrap_or("(no title)"),
    );
    task.description = str_at(&item, "/body").unwrap_or("").trim().to_string();
    task.acceptance_criteria = extract_acceptance_criteria(&task.description);
    task.labels = label_names(&item);
    task.kind = kind_of(str_at(&item, "/type/name"), &task.labels);
    (task.status, task.raw_status) = status_of(
        str_at(&item, "/state").unwrap_or("open"),
        str_at(&item, "/state_reason"),
        &task.labels,
    );
    task.priority = labels::priority_from(&task.labels);
    task.assignee = str_at(&item, "/assignee/login")
        .or_else(|| str_at(&item, "/assignees/0/login"))
        .map(str::to_string);
    task.reporter = str_at(&item, "/user/login").map(str::to_string);

    let pulled = now();
    task.created_at = parse_time(str_at(&item, "/created_at")).unwrap_or(pulled);
    task.updated_at = parse_time(str_at(&item, "/updated_at")).unwrap_or(task.created_at);
    task.pulled_at = pulled;
    task.repo = Some(repo);
    task.raw = item;
    Ok(task)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn l(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn statuses() {
        assert_eq!(status_of("open", None, &[]), (TaskStatus::Todo, "open".into()));
        assert_eq!(
            status_of("open", Some("reopened"), &l(&["in progress"])),
            (TaskStatus::InProgress, "in progress".into())
        );
        assert_eq!(
            status_of("closed", Some("completed"), &l(&["in progress"])).0,
            TaskStatus::Done
        );
        assert_eq!(
            status_of("closed", Some("not_planned"), &[]),
            (TaskStatus::Cancelled, "closed (not_planned)".into())
        );
        assert_eq!(status_of("closed", None, &[]).0, TaskStatus::Done);
    }

    #[test]
    fn kinds() {
        assert_eq!(kind_of(None, &[]), TaskKind::Task);
        assert_eq!(kind_of(None, &l(&["enhancement"])), TaskKind::Story);
        assert_eq!(kind_of(Some("Bug"), &l(&["enhancement"])), TaskKind::Bug);
    }

    #[test]
    fn repos_from_urls() {
        let repo = repo_of(&json!({ "repository_url": "https://ghe.example.com/api/v3/repos/acme/api" })).unwrap();
        assert_eq!(repo.slug(), "acme/api");
        let repo = repo_of(&json!({ "repository": { "full_name": "acme/web" } })).unwrap();
        assert_eq!(repo.slug(), "acme/web");
        assert!(repo_of(&json!({})).is_none());
    }
}
