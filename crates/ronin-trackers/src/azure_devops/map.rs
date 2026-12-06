//! Azure DevOps work item JSON → `Task`. Like Jira's mapper, missing or renamed fields degrade
//! to defaults instead of failing the pull.

use ronin_core::task::{
    ExternalRef, Priority, Task, TaskKind, TaskLink, TaskLinkKind, TaskStatus, TrackerKind, extract_acceptance_criteria,
};
use ronin_core::time::now;
use ronin_core::{Result, RoninError};
use serde_json::Value;

use crate::html;
use crate::jira::{criteria_lines, kind_of as jira_kind_of, link_kind, parse_time};
use crate::repos::{Hints, Repos};

fn str_at<'a>(value: &'a Value, pointer: &str) -> Option<&'a str> {
    value.pointer(pointer).and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn field<'a>(fields: &'a Value, name: &str) -> Option<&'a Value> {
    fields.get(name).filter(|v| !v.is_null())
}

fn field_str<'a>(fields: &'a Value, name: &str) -> Option<&'a str> {
    field(fields, name)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
}

/// Stock process states map through `TaskStatus::normalize`, except Agile/Scrum's "Removed",
/// which is a cancellation, not a backlog item.
pub fn status_of(state: &str) -> TaskStatus {
    match state.trim().to_ascii_lowercase().as_str() {
        "removed" | "cut" => TaskStatus::Cancelled,
        _ => TaskStatus::normalize(state),
    }
}

/// Work item types of the stock processes; anything custom falls back to Jira's name heuristic.
pub fn kind_of(work_item_type: &str) -> TaskKind {
    match work_item_type.trim().to_ascii_lowercase().as_str() {
        "bug" => TaskKind::Bug,
        "user story" | "product backlog item" | "requirement" => TaskKind::Story,
        "task" | "issue" | "impediment" => TaskKind::Task,
        "epic" | "feature" => TaskKind::Epic,
        other => jira_kind_of(other, false),
    }
}

/// `Microsoft.VSTS.Common.Priority`: 1 (highest) to 4.
pub fn priority_of(value: Option<&Value>) -> Priority {
    let n = value.and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok())));
    match n {
        Some(1) => Priority::Highest,
        Some(2) => Priority::High,
        Some(3) => Priority::Medium,
        Some(4) => Priority::Low,
        _ => Priority::Unknown,
    }
}

/// An identity field: an IdentityRef object in 7.x, a `Name <email>` string in older APIs.
fn person(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(s) => {
            let name = s.split('<').next().unwrap_or(s).trim();
            Some(if name.is_empty() { s.trim() } else { name }.to_string()).filter(|s| !s.is_empty())
        }
        v => ["/displayName", "/uniqueName", "/id"]
            .iter()
            .find_map(|p| str_at(v, p))
            .map(str::to_string),
    }
}

/// `System.Tags` is one string: `"backend; repo:github:acme/api"`.
pub fn tags(value: Option<&str>) -> Vec<String> {
    value
        .unwrap_or("")
        .split(';')
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .collect()
}

/// `A\B\C` → `A\B\C`, `A\B`, `A`: the most specific mapped area path wins.
fn area_ancestors(area: &str) -> Vec<String> {
    let parts: Vec<&str> = area.split('\\').filter(|p| !p.is_empty()).collect();
    (1..=parts.len()).rev().map(|n| parts[..n].join("\\")).collect()
}

/// The id at the end of a work item API url (`…/_apis/wit/workItems/12`).
fn work_item_id(url: &str) -> Option<u64> {
    let (prefix, id) = url.trim_end_matches('/').rsplit_once('/')?;
    prefix
        .to_ascii_lowercase()
        .ends_with("/workitems")
        .then(|| id.parse().ok())?
}

pub struct Mapper {
    /// The organization or collection url, with a trailing slash.
    pub org: String,
    pub project: String,
    pub repos: Repos,
    pub ac_field: Option<String>,
}

impl Mapper {
    /// The web page of a work item, for when `_links.html` is absent.
    pub fn web_url(&self, project: &str, id: u64) -> String {
        format!("{}{}/_workitems/edit/{id}", self.org, super::encode_segment(project))
    }

    pub fn task(&self, item: Value) -> Result<Task> {
        let id = item
            .get("id")
            .and_then(Value::as_u64)
            .ok_or_else(|| RoninError::provider("azure_devops", "work item without an id in the response"))?;
        let key = id.to_string();
        let fields = item.get("fields").cloned().unwrap_or(Value::Null);
        let project = field_str(&fields, "System.TeamProject")
            .unwrap_or(&self.project)
            .to_string();
        let url = str_at(&item, "/_links/html/href").map_or_else(|| self.web_url(&project, id), str::to_string);

        let mut task = Task::new(
            ExternalRef {
                tracker: TrackerKind::AzureDevOps,
                key: key.clone(),
                url: Some(url),
            },
            field_str(&fields, "System.Title").unwrap_or("(no title)"),
        );
        // Bugs keep their story in repro steps; the description is often empty.
        let description = field_str(&fields, "System.Description")
            .or_else(|| field_str(&fields, "Microsoft.VSTS.TCM.ReproSteps"))
            .map(html::to_text)
            .unwrap_or_default();
        task.description = description;
        task.kind = kind_of(field_str(&fields, "System.WorkItemType").unwrap_or(""));
        task.raw_status = field_str(&fields, "System.State").unwrap_or("").to_string();
        task.status = status_of(&task.raw_status);
        task.priority = priority_of(field(&fields, "Microsoft.VSTS.Common.Priority"));
        task.labels = tags(field_str(&fields, "System.Tags"));
        task.assignee = person(field(&fields, "System.AssignedTo"));
        task.reporter = person(field(&fields, "System.CreatedBy"));

        let pulled = now();
        task.created_at = parse_time(field_str(&fields, "System.CreatedDate")).unwrap_or(pulled);
        task.updated_at = parse_time(field_str(&fields, "System.ChangedDate")).unwrap_or(task.created_at);
        task.pulled_at = pulled;

        let from_field = self
            .ac_field
            .as_deref()
            .and_then(|f| field_str(&fields, f))
            .map(html::to_text)
            .filter(|t| !t.trim().is_empty());
        task.acceptance_criteria = match from_field {
            Some(text) => criteria_lines(&text),
            None => extract_acceptance_criteria(&task.description),
        };

        task.links = self.links(&item, &project);
        let area = field_str(&fields, "System.AreaPath").unwrap_or("");
        let repo_field = self
            .repos
            .field()
            .and_then(|f| field(&fields, f))
            .and_then(|v| v.as_str().map(str::to_string).or_else(|| person(Some(v))));
        task.repo = self.repos.resolve(
            &key,
            &Hints {
                field: repo_field.as_deref(),
                labels: &task.labels,
                components: area_ancestors(area),
                project: Some(&project),
            },
        );
        task.raw = item;
        Ok(task)
    }

    /// Parent/child/related work items, hyperlinks and pull request artifacts. PR artifact links
    /// are `vstfs:///Git/PullRequestId/…` URIs: kept so callers can see a PR exists.
    fn links(&self, item: &Value, project: &str) -> Vec<TaskLink> {
        let mut links = Vec::new();
        for relation in item.get("relations").and_then(Value::as_array).into_iter().flatten() {
            let Some(url) = str_at(relation, "/url") else { continue };
            let rel = str_at(relation, "/rel").unwrap_or("");
            let name = str_at(relation, "/attributes/name");
            let comment = str_at(relation, "/attributes/comment");
            let link = match rel {
                "Hyperlink" => TaskLink {
                    kind: link_kind(url),
                    url: url.to_string(),
                    title: comment.map(str::to_string),
                },
                "ArtifactLink" if url.to_ascii_lowercase().contains("pullrequestid") => TaskLink {
                    kind: TaskLinkKind::PullRequest,
                    url: url.to_string(),
                    title: Some(name.unwrap_or("Pull Request").to_string()),
                },
                "ArtifactLink" if url.to_ascii_lowercase().contains("/git/commit/") => TaskLink {
                    kind: TaskLinkKind::Commit,
                    url: url.to_string(),
                    title: name.map(str::to_string),
                },
                _ if rel.starts_with("System.LinkTypes.") || rel.starts_with("Microsoft.VSTS.") => {
                    let Some(id) = work_item_id(url) else { continue };
                    let relation = name.map_or_else(|| relation_name(rel), str::to_lowercase);
                    TaskLink {
                        kind: TaskLinkKind::Issue,
                        url: self.web_url(project, id),
                        title: Some(format!("{relation} #{id}")),
                    }
                }
                _ => continue,
            };
            links.push(link);
        }
        links
    }
}

fn relation_name(rel: &str) -> String {
    match rel {
        "System.LinkTypes.Hierarchy-Reverse" => "parent".into(),
        "System.LinkTypes.Hierarchy-Forward" => "child".into(),
        "System.LinkTypes.Related" => "related".into(),
        "System.LinkTypes.Dependency-Forward" => "successor".into(),
        "System.LinkTypes.Dependency-Reverse" => "predecessor".into(),
        other => other.rsplit('.').next().unwrap_or(other).to_lowercase(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn statuses_kinds_priorities() {
        let cases = [
            ("New", TaskStatus::Todo),
            ("To Do", TaskStatus::Todo),
            ("Approved", TaskStatus::Todo),
            ("Active", TaskStatus::InProgress),
            ("Committed", TaskStatus::InProgress),
            ("Doing", TaskStatus::InProgress),
            ("Resolved", TaskStatus::Done),
            ("Closed", TaskStatus::Done),
            ("Removed", TaskStatus::Cancelled),
            ("Proposed", TaskStatus::Backlog),
        ];
        for (state, want) in cases {
            assert_eq!(status_of(state), want, "{state}");
        }
        assert_eq!(kind_of("Bug"), TaskKind::Bug);
        assert_eq!(kind_of("Product Backlog Item"), TaskKind::Story);
        assert_eq!(kind_of("User Story"), TaskKind::Story);
        assert_eq!(kind_of("Requirement"), TaskKind::Story);
        assert_eq!(kind_of("Feature"), TaskKind::Epic);
        assert_eq!(kind_of("Issue"), TaskKind::Task);
        assert_eq!(kind_of("Test Case"), TaskKind::Other);
        assert_eq!(priority_of(Some(&json!(1))), Priority::Highest);
        assert_eq!(priority_of(Some(&json!(4))), Priority::Low);
        assert_eq!(priority_of(Some(&json!("2"))), Priority::High);
        assert_eq!(priority_of(None), Priority::Unknown);
    }

    #[test]
    fn people_tags_areas_and_ids() {
        assert_eq!(
            person(Some(&json!({ "displayName": "Alice", "uniqueName": "alice@x" }))).as_deref(),
            Some("Alice")
        );
        assert_eq!(person(Some(&json!("Bob <bob@x>"))).as_deref(), Some("Bob"));
        assert_eq!(tags(Some("a; b ;;c")), ["a", "b", "c"]);
        assert_eq!(area_ancestors("A\\B\\C"), ["A\\B\\C", "A\\B", "A"]);
        assert_eq!(work_item_id("https://dev.azure.com/o/_apis/wit/workItems/12"), Some(12));
        assert_eq!(work_item_id("https://dev.azure.com/o/_apis/git/repos/12"), None);
    }
}
