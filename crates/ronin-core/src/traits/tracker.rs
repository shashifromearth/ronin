use async_trait::async_trait;

use crate::Result;
use crate::task::{Task, TaskQuery, TrackerKind};

/// Jira, Azure DevOps, GitHub Issues, Linear.
///
/// Read-only by design. Anything Ronin wants to say on a ticket goes through a
/// `CommChannel` (`JiraComment`) as a draft, so it passes the send gate like every other message.
#[async_trait]
pub trait IssueTracker: Send + Sync {
    fn kind(&self) -> TrackerKind;

    /// Implementations normalise status, priority and acceptance criteria, keep the raw payload
    /// in `Task::raw`, and resolve `Task::repo` where the tracker says which repo is affected.
    async fn pull(&self, query: &TaskQuery) -> Result<Vec<Task>>;

    /// One task by its tracker key (`PROJ-42`).
    async fn get(&self, key: &str) -> Result<Task>;

    /// Cheap authenticated call used by `ronin serve` health checks and `ronin pull --check`.
    async fn health(&self) -> Result<()> {
        Ok(())
    }
}
