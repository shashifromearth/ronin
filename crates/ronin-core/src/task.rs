//! The unified `Task`: what every issue tracker is normalised into.

use std::fmt;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::ids::TaskId;
use crate::repo::RepoRef;
use crate::time::now;

str_enum! {
    pub enum TrackerKind {
        Jira => "jira",
        AzureDevOps => "azure_devops",
        GitHub => "github",
        Linear => "linear",
    }
}

str_enum! {
    pub enum TaskKind {
        Story => "story",
        Bug => "bug",
        Task => "task",
        Epic => "epic",
        Chore => "chore",
        Spike => "spike",
        Other => "other",
    }
}

str_enum! {
    /// Ronin's normalised workflow state. The tracker's own wording is kept in `Task::raw_status`.
    pub enum TaskStatus {
        Backlog => "backlog",
        Todo => "todo",
        InProgress => "in_progress",
        InReview => "in_review",
        Blocked => "blocked",
        Done => "done",
        Cancelled => "cancelled",
    }
}

impl TaskStatus {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Done | Self::Cancelled)
    }

    /// Best-effort mapping of a tracker's workflow state name. Order matters: the more specific
    /// families are tested first ("Ready for Review" is review, not todo). Trackers with a known
    /// status category (Jira, Linear) should prefer that and use this only as a fallback.
    pub fn normalize(raw: &str) -> Self {
        const RULES: &[(&[&str], TaskStatus)] = &[
            (
                &[
                    "won't",
                    "wont",
                    "cancel",
                    "reject",
                    "invalid",
                    "duplicate",
                    "obsolete",
                    "abandon",
                ],
                TaskStatus::Cancelled,
            ),
            (
                &[
                    "done", "closed", "resolved", "complete", "released", "shipped", "merged", "fixed",
                ],
                TaskStatus::Done,
            ),
            (&["block", "on hold", "waiting", "impediment"], TaskStatus::Blocked),
            (&["review", "qa", "testing", "verif", "validat"], TaskStatus::InReview),
            (
                &[
                    "to do",
                    "todo",
                    "not started",
                    "open",
                    "new",
                    "selected",
                    "ready",
                    "planned",
                    "approved",
                ],
                TaskStatus::Todo,
            ),
            (
                &[
                    "progress",
                    "doing",
                    "active",
                    "develop",
                    "implement",
                    "started",
                    "committed",
                ],
                TaskStatus::InProgress,
            ),
            (
                &["backlog", "icebox", "triage", "proposed", "funnel"],
                TaskStatus::Backlog,
            ),
        ];
        let s = raw.trim().to_ascii_lowercase();
        RULES
            .iter()
            .find(|(needles, _)| needles.iter().any(|n| s.contains(n)))
            .map_or(TaskStatus::Backlog, |(_, status)| *status)
    }
}

str_enum! {
    pub enum Priority {
        Unknown => "unknown",
        Lowest => "lowest",
        Low => "low",
        Medium => "medium",
        High => "high",
        Highest => "highest",
    }
}

/// Where a task lives in its tracker.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ExternalRef {
    pub tracker: TrackerKind,
    /// The tracker's human key: `PROJ-42`, `acme/api#17`, `ENG-123`, `4711`.
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

impl ExternalRef {
    pub fn new(tracker: TrackerKind, key: impl Into<String>) -> Self {
        Self {
            tracker,
            key: key.into(),
            url: None,
        }
    }
}

impl fmt::Display for ExternalRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.tracker, self.key)
    }
}

str_enum! {
    pub enum TaskLinkKind {
        PullRequest => "pull_request",
        Commit => "commit",
        Issue => "issue",
        Doc => "doc",
        Other => "other",
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskLink {
    pub kind: TaskLinkKind,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Task {
    pub id: TaskId,
    pub external: ExternalRef,
    pub title: String,
    #[serde(default)]
    pub description: String,
    pub kind: TaskKind,
    pub status: TaskStatus,
    /// The tracker's own state name, e.g. "Selected for Development".
    #[serde(default)]
    pub raw_status: String,
    pub priority: Priority,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assignee: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reporter: Option<String>,
    /// The repository work happens in; resolved from labels/components/config at pull time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<RepoRef>,
    #[serde(default)]
    pub acceptance_criteria: Vec<String>,
    #[serde(default)]
    pub links: Vec<TaskLink>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub pulled_at: DateTime<Utc>,
    /// The tracker's payload, for fields Ronin does not model yet.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub raw: Value,
}

impl Task {
    pub fn new(external: ExternalRef, title: impl Into<String>) -> Self {
        let at = now();
        Self {
            id: TaskId::new(),
            external,
            title: title.into(),
            description: String::new(),
            kind: TaskKind::Task,
            status: TaskStatus::Todo,
            raw_status: String::new(),
            priority: Priority::Unknown,
            labels: Vec::new(),
            assignee: None,
            reporter: None,
            repo: None,
            acceptance_criteria: Vec::new(),
            links: Vec::new(),
            created_at: at,
            updated_at: at,
            pulled_at: at,
            raw: Value::Null,
        }
    }

    /// The tracker key (`PROJ-42`). This is what humans, branches and commits refer to.
    pub fn key(&self) -> &str {
        &self.external.key
    }

    #[must_use]
    pub fn with_repo(mut self, repo: RepoRef) -> Self {
        self.repo = Some(repo);
        self
    }

    #[must_use]
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = description.into();
        if self.acceptance_criteria.is_empty() {
            self.acceptance_criteria = extract_acceptance_criteria(&self.description);
        }
        self
    }
}

/// What to pull from a tracker. `raw` is passed through verbatim (JQL, WIQL, a GitHub search
/// string, a Linear filter) and wins over the structured fields when the tracker supports it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskQuery {
    pub project: Option<String>,
    pub raw: Option<String>,
    pub assignee: Option<String>,
    pub statuses: Vec<TaskStatus>,
    pub labels: Vec<String>,
    pub updated_since: Option<DateTime<Utc>>,
    pub limit: usize,
}

impl Default for TaskQuery {
    fn default() -> Self {
        Self {
            project: None,
            raw: None,
            assignee: None,
            statuses: Vec::new(),
            labels: Vec::new(),
            updated_since: None,
            limit: 50,
        }
    }
}

/// Pulls the bullet list under an "Acceptance Criteria" heading (Markdown or Jira wiki markup).
pub fn extract_acceptance_criteria(text: &str) -> Vec<String> {
    let mut in_section = false;
    let mut items = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if is_ac_heading(line) {
            in_section = true;
            continue;
        }
        if !in_section || line.is_empty() {
            continue;
        }
        match strip_bullet(line) {
            Some(item) if !item.is_empty() => items.push(item.to_string()),
            // Prose between the heading and the first bullet.
            _ if items.is_empty() => {}
            _ => break,
        }
    }
    items
}

fn is_ac_heading(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    // Jira wiki headings: "h3. Acceptance criteria"
    let body = if bytes.len() > 3 && bytes[0] == b'h' && bytes[1].is_ascii_digit() && bytes[2] == b'.' {
        &lower[3..]
    } else {
        &lower
    };
    let body = body.trim_matches(|c: char| matches!(c, '#' | '*' | '_' | ':' | ' ' | '='));
    matches!(body, "acceptance criteria" | "acceptance criterion" | "ac")
}

fn strip_bullet(line: &str) -> Option<&str> {
    const PREFIXES: &[&str] = &[
        "- [ ] ", "- [x] ", "- [X] ", "* [ ] ", "* [x] ", "- ", "* ", "+ ", "• ", "# ",
    ];
    if let Some(rest) = PREFIXES.iter().find_map(|p| line.strip_prefix(p)) {
        return Some(rest.trim());
    }
    let digits = line.chars().take_while(char::is_ascii_digit).count();
    if digits > 0 {
        let rest = &line[digits..];
        if let Some(rest) = rest.strip_prefix(". ").or_else(|| rest.strip_prefix(") ")) {
            return Some(rest.trim());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_common_workflow_names() {
        let cases = [
            ("To Do", TaskStatus::Todo),
            ("Selected for Development", TaskStatus::Todo),
            ("Not Started", TaskStatus::Todo),
            ("In Progress", TaskStatus::InProgress),
            ("Code Review", TaskStatus::InReview),
            ("Ready for Review", TaskStatus::InReview),
            ("Blocked", TaskStatus::Blocked),
            ("Done", TaskStatus::Done),
            ("Closed", TaskStatus::Done),
            ("Won't Do", TaskStatus::Cancelled),
            ("Icebox", TaskStatus::Backlog),
            ("Something Custom", TaskStatus::Backlog),
        ];
        for (raw, want) in cases {
            assert_eq!(TaskStatus::normalize(raw), want, "{raw}");
        }
    }

    #[test]
    fn extracts_markdown_acceptance_criteria() {
        let text = "Intro.\n\n## Acceptance Criteria\nMust hold:\n- [ ] returns 429 after 5 tries\n- logs the IP\n\n## Notes\n- not this";
        assert_eq!(
            extract_acceptance_criteria(text),
            vec!["returns 429 after 5 tries", "logs the IP"]
        );
    }

    #[test]
    fn extracts_jira_wiki_acceptance_criteria() {
        let text = "h3. Acceptance criteria\n# first\n# second\nh3. Other";
        assert_eq!(extract_acceptance_criteria(text), vec!["first", "second"]);
    }

    #[test]
    fn enum_parsing_is_forgiving() {
        assert_eq!("In Progress".parse::<TaskStatus>().unwrap(), TaskStatus::InProgress);
        assert_eq!("azure-devops".parse::<TrackerKind>().unwrap(), TrackerKind::AzureDevOps);
        assert!("someday".parse::<TaskStatus>().is_err());
    }
}
