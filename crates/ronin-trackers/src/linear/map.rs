//! Linear issue JSON (GraphQL `Issue`) → `Task`. Descriptions are Markdown already.

use ronin_core::task::{
    ExternalRef, Priority, Task, TaskKind, TaskLink, TaskLinkKind, TaskStatus, TrackerKind, extract_acceptance_criteria,
};
use ronin_core::time::now;
use ronin_core::{Result, RoninError};
use serde_json::Value;

use crate::jira::{link_kind, parse_time};
use crate::labels;
use crate::repos::{Hints, Repos};

/// Everything Ronin reads from an issue; the rest stays reachable through `Task::raw`.
pub const ISSUE_FIELDS: &str = "id identifier title description priority priorityLabel url branchName \
createdAt updatedAt startedAt completedAt canceledAt dueDate estimate \
state { name type } team { key name } project { name } \
assignee { name displayName email } creator { name displayName email } \
labels { nodes { name } } parent { identifier title url } \
attachments { nodes { title url } }";

fn str_at<'a>(value: &'a Value, pointer: &str) -> Option<&'a str> {
    value.pointer(pointer).and_then(Value::as_str).filter(|s| !s.is_empty())
}

/// The state type is authoritative; the state name refines `started` (review, blocked) and can
/// mark a not-yet-started state as blocked. Unknown types fall back to the name.
pub fn status_of(state_type: Option<&str>, name: &str) -> TaskStatus {
    let guess = TaskStatus::normalize(name);
    match state_type {
        Some("triage") => TaskStatus::Backlog,
        Some("backlog" | "unstarted") if guess == TaskStatus::Blocked => TaskStatus::Blocked,
        Some("backlog" | "unstarted") => TaskStatus::Todo,
        Some("started") => match guess {
            TaskStatus::Blocked | TaskStatus::InReview | TaskStatus::InProgress => guess,
            _ => TaskStatus::InProgress,
        },
        Some("completed") => TaskStatus::Done,
        Some("canceled" | "cancelled") => TaskStatus::Cancelled,
        _ => guess,
    }
}

/// Linear's 0 (none) to 4 (low).
pub fn priority_of(value: Option<i64>) -> Priority {
    match value {
        Some(1) => Priority::Highest,
        Some(2) => Priority::High,
        Some(3) => Priority::Medium,
        Some(4) => Priority::Low,
        _ => Priority::Unknown,
    }
}

fn person(value: Option<&Value>) -> Option<String> {
    let value = value?;
    ["/displayName", "/name", "/email"]
        .iter()
        .find_map(|p| str_at(value, p))
        .map(str::to_string)
}

fn nodes<'a>(value: &'a Value, pointer: &str) -> impl Iterator<Item = &'a Value> {
    value.pointer(pointer).and_then(Value::as_array).into_iter().flatten()
}

pub struct Mapper {
    pub repos: Repos,
}

impl Mapper {
    pub fn task(&self, issue: Value) -> Result<Task> {
        let key = str_at(&issue, "/identifier")
            .ok_or_else(|| RoninError::provider("linear", "issue without an identifier in the response"))?
            .to_string();
        let mut task = Task::new(
            ExternalRef {
                tracker: TrackerKind::Linear,
                key: key.clone(),
                url: str_at(&issue, "/url").map(str::to_string),
            },
            str_at(&issue, "/title").unwrap_or("(no title)"),
        );
        task.description = str_at(&issue, "/description").unwrap_or("").trim().to_string();
        task.acceptance_criteria = extract_acceptance_criteria(&task.description);
        task.labels = nodes(&issue, "/labels/nodes")
            .filter_map(|l| str_at(l, "/name"))
            .map(str::to_string)
            .collect();
        task.kind = labels::kind_of(&task.labels).unwrap_or(TaskKind::Task);
        task.raw_status = str_at(&issue, "/state/name").unwrap_or("").to_string();
        task.status = status_of(str_at(&issue, "/state/type"), &task.raw_status);
        task.priority = priority_of(issue.get("priority").and_then(Value::as_f64).map(|p| p as i64));
        task.assignee = person(issue.get("assignee"));
        task.reporter = person(issue.get("creator"));

        let pulled = now();
        task.created_at = parse_time(str_at(&issue, "/createdAt")).unwrap_or(pulled);
        task.updated_at = parse_time(str_at(&issue, "/updatedAt")).unwrap_or(task.created_at);
        task.pulled_at = pulled;

        if let Some(parent) = issue.get("parent").filter(|p| !p.is_null())
            && let (Some(id), Some(url)) = (str_at(parent, "/identifier"), str_at(parent, "/url"))
        {
            let title = str_at(parent, "/title").map(|t| format!(": {t}")).unwrap_or_default();
            task.links.push(TaskLink {
                kind: TaskLinkKind::Issue,
                url: url.to_string(),
                title: Some(format!("parent {id}{title}")),
            });
        }
        for attachment in nodes(&issue, "/attachments/nodes") {
            if let Some(url) = str_at(attachment, "/url") {
                task.links.push(TaskLink {
                    kind: link_kind(url),
                    url: url.to_string(),
                    title: str_at(attachment, "/title").map(str::to_string),
                });
            }
        }

        let project = str_at(&issue, "/project/name").map(str::to_string);
        task.repo = self.repos.resolve(
            &key,
            &Hints {
                field: None,
                labels: &task.labels,
                components: project.into_iter().collect(),
                project: str_at(&issue, "/team/key").or_else(|| key.split('-').next()),
            },
        );
        task.raw = issue;
        Ok(task)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statuses_follow_state_types() {
        let cases = [
            (Some("triage"), "Triage", TaskStatus::Backlog),
            (Some("backlog"), "Backlog", TaskStatus::Todo),
            (Some("unstarted"), "Todo", TaskStatus::Todo),
            (Some("unstarted"), "Blocked", TaskStatus::Blocked),
            (Some("started"), "In Progress", TaskStatus::InProgress),
            (Some("started"), "In Review", TaskStatus::InReview),
            (Some("started"), "Custom", TaskStatus::InProgress),
            (Some("completed"), "Shipped", TaskStatus::Done),
            (Some("canceled"), "Duplicate", TaskStatus::Cancelled),
            (None, "Done", TaskStatus::Done),
        ];
        for (state_type, name, want) in cases {
            assert_eq!(status_of(state_type, name), want, "{state_type:?} / {name}");
        }
    }

    #[test]
    fn priorities() {
        assert_eq!(priority_of(Some(0)), Priority::Unknown);
        assert_eq!(priority_of(Some(1)), Priority::Highest);
        assert_eq!(priority_of(Some(2)), Priority::High);
        assert_eq!(priority_of(Some(3)), Priority::Medium);
        assert_eq!(priority_of(Some(4)), Priority::Low);
        assert_eq!(priority_of(None), Priority::Unknown);
    }
}
