//! Artifacts: everything a run produces that a human may want to look at.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::ids::{ArtifactId, RunId, TaskId};
use crate::time::now;

str_enum! {
    pub enum ArtifactKind {
        Plan => "plan",
        Patch => "patch",
        Commit => "commit",
        PullRequest => "pull_request",
        TestReport => "test_report",
        AnalysisReport => "analysis_report",
        ReviewComments => "review_comments",
        Document => "document",
        StatusCard => "status_card",
        RunLog => "run_log",
        Other => "other",
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ArtifactContent {
    Text { body: String },
    Json { value: Value },
    Link { url: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Artifact {
    pub id: ArtifactId,
    pub run_id: RunId,
    pub task_id: TaskId,
    pub kind: ArtifactKind,
    pub name: String,
    pub content: ArtifactContent,
    pub created_at: DateTime<Utc>,
}

impl Artifact {
    pub fn new(
        run_id: RunId,
        task_id: TaskId,
        kind: ArtifactKind,
        name: impl Into<String>,
        content: ArtifactContent,
    ) -> Self {
        Self {
            id: ArtifactId::new(),
            run_id,
            task_id,
            kind,
            name: name.into(),
            content,
            created_at: now(),
        }
    }
}
