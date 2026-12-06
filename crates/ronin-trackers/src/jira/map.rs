//! Jira issue JSON → `Task`. Pure functions over `serde_json::Value`, so fields a site has
//! removed or renamed degrade to defaults instead of failing the whole pull.

use std::collections::BTreeMap;

use chrono::{DateTime, SubsecRound, Utc};
use reqwest::Url;
use ronin_core::repo::RepoRef;
use ronin_core::task::{
    ExternalRef, Priority, Task, TaskKind, TaskLink, TaskLinkKind, TaskStatus, TrackerKind, extract_acceptance_criteria,
};
use ronin_core::time::now;
use ronin_core::{Result, RoninError};
use serde_json::Value;

use super::RepoMapping;
use crate::adf::field_text;

pub const BASE_FIELDS: &[&str] = &[
    "summary",
    "description",
    "issuetype",
    "status",
    "resolution",
    "priority",
    "labels",
    "assignee",
    "reporter",
    "created",
    "updated",
    "issuelinks",
    "components",
    "parent",
    "project",
];

/// Where a task's code lives, checked in order: the configured custom field, a `repo:` label,
/// a component mapping, a project mapping, then the default.
pub struct RepoResolver {
    field: Option<String>,
    label_prefix: Option<String>,
    components: BTreeMap<String, RepoRef>,
    projects: BTreeMap<String, RepoRef>,
    default: Option<RepoRef>,
}

fn parse_repo(value: &str, origin: &str) -> Result<RepoRef> {
    value
        .parse()
        .map_err(|e| RoninError::Config(format!("jira repos.{origin}: {e}")))
}

impl RepoResolver {
    pub fn new(mapping: &RepoMapping) -> Result<Self> {
        let map = |entries: &BTreeMap<String, String>, origin: &str, norm: fn(&str) -> String| {
            entries
                .iter()
                .map(|(k, v)| Ok((norm(k), parse_repo(v, &format!("{origin}.{k}"))?)))
                .collect::<Result<BTreeMap<_, _>>>()
        };
        Ok(Self {
            field: mapping.field.clone().filter(|f| !f.is_empty()),
            label_prefix: mapping.label_prefix.clone().filter(|p| !p.is_empty()),
            components: map(&mapping.components, "components", |k| k.to_lowercase())?,
            projects: map(&mapping.projects, "projects", |k| k.to_uppercase())?,
            default: mapping
                .default
                .as_deref()
                .map(|d| parse_repo(d, "default"))
                .transpose()?,
        })
    }

    pub fn field(&self) -> Option<&str> {
        self.field.as_deref()
    }

    fn resolve(&self, key: &str, fields: &Value, project: &str, labels: &[String]) -> Option<RepoRef> {
        let parsed = |value: &str, origin: &str| match value.trim().parse::<RepoRef>() {
            Ok(repo) => Some(repo),
            Err(e) => {
                tracing::warn!(issue = key, origin, "ignoring repository hint: {e}");
                None
            }
        };
        if let Some(value) = self.field.as_deref().and_then(|f| fields.get(f)).and_then(field_text)
            && let Some(repo) = parsed(&value, "field")
        {
            return Some(repo);
        }
        if let Some(prefix) = &self.label_prefix
            && let Some(repo) = labels
                .iter()
                .filter_map(|l| l.strip_prefix(prefix.as_str()))
                .find_map(|v| parsed(v, "label"))
        {
            return Some(repo);
        }
        let components = fields.get("components").and_then(Value::as_array).into_iter().flatten();
        if let Some(repo) = components
            .filter_map(|c| c.get("name").and_then(Value::as_str))
            .find_map(|name| self.components.get(&name.to_lowercase()))
        {
            return Some(repo.clone());
        }
        self.projects
            .get(&project.to_uppercase())
            .or(self.default.as_ref())
            .cloned()
    }
}

pub struct Mapper {
    pub base: Url,
    pub repos: RepoResolver,
    pub ac_field: Option<String>,
}

fn str_at<'a>(value: &'a Value, pointer: &str) -> Option<&'a str> {
    value.pointer(pointer).and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn person(value: Option<&Value>) -> Option<String> {
    let value = value?;
    ["displayName", "name", "emailAddress", "accountId"]
        .iter()
        .find_map(|k| str_at(value, &format!("/{k}")))
        .map(str::to_string)
}

pub fn parse_time(value: Option<&str>) -> Option<DateTime<Utc>> {
    let value = value?;
    DateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%S%.f%z")
        .or_else(|_| DateTime::parse_from_rfc3339(value))
        .ok()
        .map(|d| d.with_timezone(&Utc).trunc_subsecs(3))
}

/// Jira's status category is authoritative for open/active/closed; the status name refines it
/// (review, blocked) and the resolution separates "won't do" from done.
pub fn status_of(name: &str, category: Option<&str>, resolution: Option<&str>) -> TaskStatus {
    let guess = TaskStatus::normalize(name);
    let cancelled = |s: &str| TaskStatus::normalize(s) == TaskStatus::Cancelled;
    match category {
        Some("done") if guess == TaskStatus::Cancelled || resolution.is_some_and(cancelled) => TaskStatus::Cancelled,
        Some("done") => TaskStatus::Done,
        Some("indeterminate") => match guess {
            TaskStatus::Blocked | TaskStatus::InReview | TaskStatus::InProgress => guess,
            _ => TaskStatus::InProgress,
        },
        Some("new") => match guess {
            TaskStatus::Backlog | TaskStatus::Todo | TaskStatus::Blocked => guess,
            _ => TaskStatus::Todo,
        },
        _ => guess,
    }
}

pub fn kind_of(issue_type: &str, subtask: bool) -> TaskKind {
    let n = issue_type.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| n.contains(w));
    if has(&["bug", "defect", "incident", "problem"]) {
        TaskKind::Bug
    } else if has(&["epic", "initiative"]) {
        TaskKind::Epic
    } else if has(&["story", "feature", "improvement"]) {
        TaskKind::Story
    } else if has(&["spike", "research", "investigation"]) {
        TaskKind::Spike
    } else if has(&["chore", "maintenance", "tech debt", "refactor"]) {
        TaskKind::Chore
    } else if subtask || has(&["task"]) {
        TaskKind::Task
    } else {
        TaskKind::Other
    }
}

pub fn priority_of(name: &str) -> Priority {
    let n = name.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| n.contains(w));
    if has(&["highest", "blocker", "critical", "urgent", "p0"]) {
        Priority::Highest
    } else if has(&["lowest", "trivial", "p4", "p5"]) {
        Priority::Lowest
    } else if has(&["high", "major", "p1"]) {
        Priority::High
    } else if has(&["low", "minor", "p3"]) {
        Priority::Low
    } else if has(&["medium", "normal", "p2"]) {
        Priority::Medium
    } else {
        Priority::Unknown
    }
}

/// A dedicated acceptance-criteria field usually holds a bare list, without a heading.
pub(crate) fn criteria_lines(text: &str) -> Vec<String> {
    let headed = extract_acceptance_criteria(text);
    if !headed.is_empty() {
        return headed;
    }
    text.lines()
        .map(|l| {
            let l = l.trim().trim_start_matches(['-', '*', '+', '•', '#']).trim_start();
            let l = l
                .strip_prefix("[ ]")
                .or_else(|| l.strip_prefix("[x]"))
                .unwrap_or(l)
                .trim_start();
            let digits = l.chars().take_while(char::is_ascii_digit).count();
            match l[digits..]
                .strip_prefix(". ")
                .or_else(|| l[digits..].strip_prefix(") "))
            {
                Some(rest) if digits > 0 => rest.trim(),
                _ => l.trim(),
            }
        })
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
}

/// Classifies a remote link (Jira's "web links" and dev-tool integrations) by its URL.
pub fn link_kind(url: &str) -> TaskLinkKind {
    let u = url.to_lowercase();
    if u.contains("/pull/")
        || u.contains("/pull-requests/")
        || u.contains("/merge_requests/")
        || u.contains("/pullrequest/")
    {
        TaskLinkKind::PullRequest
    } else if u.contains("/commit/") || u.contains("/commits/") {
        TaskLinkKind::Commit
    } else if u.contains("/browse/") || u.contains("/issues/") {
        TaskLinkKind::Issue
    } else if u.contains("/wiki/") || u.contains("confluence") || u.contains("docs.") {
        TaskLinkKind::Doc
    } else {
        TaskLinkKind::Other
    }
}

impl Mapper {
    pub fn browse(&self, key: &str) -> String {
        self.base
            .join(&format!("browse/{key}"))
            .map_or_else(|_| format!("{}browse/{key}", self.base), |u| u.to_string())
    }

    pub fn task(&self, mut issue: Value) -> Result<Task> {
        let key = str_at(&issue, "/key")
            .ok_or_else(|| RoninError::provider("jira", "issue without a key in the response"))?
            .to_string();
        if let Some(object) = issue.as_object_mut() {
            object.remove("renderedFields");
            object.remove("expand");
        }
        let fields = issue.get("fields").cloned().unwrap_or(Value::Null);

        let mut task = Task::new(
            ExternalRef {
                tracker: TrackerKind::Jira,
                key: key.clone(),
                url: Some(self.browse(&key)),
            },
            str_at(&fields, "/summary").unwrap_or("(no summary)"),
        );
        task.description = fields.get("description").and_then(field_text).unwrap_or_default();
        task.kind = kind_of(
            str_at(&fields, "/issuetype/name").unwrap_or(""),
            fields
                .pointer("/issuetype/subtask")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        );
        task.raw_status = str_at(&fields, "/status/name").unwrap_or("").to_string();
        task.status = status_of(
            &task.raw_status,
            str_at(&fields, "/status/statusCategory/key"),
            str_at(&fields, "/resolution/name"),
        );
        task.priority = str_at(&fields, "/priority/name").map_or(Priority::Unknown, priority_of);
        task.labels = fields
            .get("labels")
            .and_then(Value::as_array)
            .map(|ls| ls.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default();
        task.assignee = person(fields.get("assignee"));
        task.reporter = person(fields.get("reporter"));

        let pulled = now();
        task.created_at = parse_time(str_at(&fields, "/created")).unwrap_or(pulled);
        task.updated_at = parse_time(str_at(&fields, "/updated")).unwrap_or(task.created_at);
        task.pulled_at = pulled;

        let from_field = self
            .ac_field
            .as_deref()
            .and_then(|f| fields.get(f))
            .and_then(field_text);
        task.acceptance_criteria = match from_field {
            Some(text) => criteria_lines(&text),
            None => extract_acceptance_criteria(&task.description),
        };

        task.links = self.issue_links(&fields);
        let project = str_at(&fields, "/project/key")
            .map_or_else(|| key.split('-').next().unwrap_or("").to_string(), str::to_string);
        task.repo = self.repos.resolve(&key, &fields, &project, &task.labels);
        task.raw = issue;
        Ok(task)
    }

    fn issue_links(&self, fields: &Value) -> Vec<TaskLink> {
        let mut links = Vec::new();
        let mut push = |relation: &str, other: &Value| {
            if let Some(key) = str_at(other, "/key") {
                let summary = str_at(other, "/fields/summary")
                    .map(|s| format!(": {s}"))
                    .unwrap_or_default();
                links.push(TaskLink {
                    kind: TaskLinkKind::Issue,
                    url: self.browse(key),
                    title: Some(format!("{relation} {key}{summary}")),
                });
            }
        };
        if let Some(parent) = fields.get("parent") {
            push("parent", parent);
        }
        for link in fields.get("issuelinks").and_then(Value::as_array).into_iter().flatten() {
            if let Some(other) = link.get("outwardIssue") {
                push(str_at(link, "/type/outward").unwrap_or("relates to"), other);
            } else if let Some(other) = link.get("inwardIssue") {
                push(str_at(link, "/type/inward").unwrap_or("relates to"), other);
            }
        }
        links
    }

    pub fn remote_links(&self, response: &Value) -> Vec<TaskLink> {
        response
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|link| {
                let url = str_at(link, "/object/url")?;
                Some(TaskLink {
                    kind: link_kind(url),
                    url: url.to_string(),
                    title: str_at(link, "/object/title").map(str::to_string),
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statuses_use_category_then_name_then_resolution() {
        let cases = [
            ("Selected for Development", Some("new"), None, TaskStatus::Todo),
            ("Backlog", Some("new"), None, TaskStatus::Backlog),
            ("Custom Intake", Some("new"), None, TaskStatus::Backlog),
            ("Doing", Some("indeterminate"), None, TaskStatus::InProgress),
            ("Ready for QA", Some("indeterminate"), None, TaskStatus::InReview),
            ("Waiting for customer", Some("indeterminate"), None, TaskStatus::Blocked),
            ("Open", Some("indeterminate"), None, TaskStatus::InProgress),
            ("Done", Some("done"), Some("Fixed"), TaskStatus::Done),
            ("Closed", Some("done"), Some("Duplicate"), TaskStatus::Cancelled),
            ("Won't Do", Some("done"), None, TaskStatus::Cancelled),
            ("In Progress", None, None, TaskStatus::InProgress),
        ];
        for (name, category, resolution, want) in cases {
            assert_eq!(
                status_of(name, category, resolution),
                want,
                "{name} / {category:?} / {resolution:?}"
            );
        }
    }

    #[test]
    fn kinds_and_priorities() {
        assert_eq!(kind_of("Bug", false), TaskKind::Bug);
        assert_eq!(kind_of("Sub-task", true), TaskKind::Task);
        assert_eq!(kind_of("New Feature", false), TaskKind::Story);
        assert_eq!(kind_of("Weird", true), TaskKind::Task);
        assert_eq!(kind_of("Weird", false), TaskKind::Other);
        assert_eq!(priority_of("Highest"), Priority::Highest);
        assert_eq!(priority_of("Lowest"), Priority::Lowest);
        assert_eq!(priority_of("P1 - High"), Priority::High);
        assert_eq!(priority_of("Minor"), Priority::Low);
        assert_eq!(priority_of("Whenever"), Priority::Unknown);
    }

    #[test]
    fn parses_jira_timestamps() {
        let t = parse_time(Some("2026-11-30T09:15:42.123+0100")).unwrap();
        assert_eq!(t.to_rfc3339(), "2026-11-30T08:15:42.123+00:00");
        assert!(parse_time(Some("2026-11-30T08:15:42Z")).is_some());
        assert!(parse_time(Some("yesterday")).is_none());
    }

    #[test]
    fn criteria_lines_strip_markers() {
        assert_eq!(
            criteria_lines("- [ ] one\n2. two\n* three\n\n"),
            vec!["one", "two", "three"]
        );
        assert_eq!(criteria_lines("## Acceptance criteria\n- a\n- b"), vec!["a", "b"]);
    }

    #[test]
    fn link_kinds() {
        assert_eq!(
            link_kind("https://github.com/acme/api/pull/17"),
            TaskLinkKind::PullRequest
        );
        assert_eq!(
            link_kind("https://gitlab.com/acme/api/-/merge_requests/3"),
            TaskLinkKind::PullRequest
        );
        assert_eq!(
            link_kind("https://dev.azure.com/o/p/_git/r/pullrequest/12"),
            TaskLinkKind::PullRequest
        );
        assert_eq!(
            link_kind("https://github.com/acme/api/commit/abc"),
            TaskLinkKind::Commit
        );
        assert_eq!(link_kind("https://acme.atlassian.net/wiki/spaces/X"), TaskLinkKind::Doc);
        assert_eq!(link_kind("https://example.com"), TaskLinkKind::Other);
    }
}
