use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::Result;
use crate::repo::RepoRef;
use crate::task::TrackerKind;

str_enum! {
    /// How someone asked for Ronin on an issue or pull request.
    pub enum TriggerKind {
        /// A label was added (`ronin:fix`).
        Label => "label",
        /// A comment that starts with the command (`/ronin fix`).
        Comment => "comment",
    }
}

/// Something that happened on the code host that may ask Ronin for a run. Sources report what
/// happened and who did it; whether it starts a run (the command, who may ask, limits) is the
/// scheduler's decision, the same for every host.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TriggerEvent {
    /// Stable and unique per source: the same label event or comment always has the same id, so
    /// one is acted on at most once.
    pub id: String,
    pub kind: TriggerKind,
    pub repo: RepoRef,
    /// The issue or pull request number.
    pub number: u64,
    pub is_pull_request: bool,
    /// The host login of whoever added the label or wrote the comment.
    pub actor: String,
    /// The host vouches for the actor's access to the repository: a collaborator, member or
    /// owner writing a comment, or anyone who could add a label (that takes triage access).
    pub actor_has_access: bool,
    /// The label's name, or the comment's body.
    pub text: String,
    /// The comment or the issue on the host's web UI.
    pub url: String,
    pub at: DateTime<Utc>,
}

impl TriggerEvent {
    /// The tracker key of the issue or pull request: `owner/name#17`.
    pub fn key(&self) -> String {
        format!("{}#{}", self.repo.slug(), self.number)
    }
}

/// A code host Ronin watches for labels and comments that ask for runs (GitHub today).
///
/// Read-only: a source never writes to the host. Anything Ronin says back is a draft comment
/// through the send gate.
#[async_trait]
pub trait TriggerSource: Send + Sync {
    /// `github`: names the source in logs and audit entries.
    fn name(&self) -> &str;

    /// The tracker that resolves the issue keys this source reports.
    fn tracker(&self) -> TrackerKind;

    /// Labels added and comments written at or after `since`, oldest first.
    async fn poll(&self, since: DateTime<Utc>) -> Result<Vec<TriggerEvent>>;

    /// The login the source's own token belongs to: who `me` is in an allow-list.
    async fn whoami(&self) -> Result<String>;
}
