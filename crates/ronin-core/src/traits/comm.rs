use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::Result;
use crate::draft::{ChannelKind, Draft};
use crate::ids::{RunId, TaskId};
use crate::policy::ApprovedDraft;
use crate::time::now;

/// What a mode wants to say, before it becomes a draft.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OutboundMessage {
    /// Channel-specific: `#eng`, `pm@example.com`, `PROJ-42`, `acme/api#17`.
    pub address: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<RunId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<TaskId>,
}

impl OutboundMessage {
    pub fn new(address: impl Into<String>, body: impl Into<String>) -> Self {
        Self {
            address: address.into(),
            subject: None,
            body: body.into(),
            run_id: None,
            task_id: None,
        }
    }

    #[must_use]
    pub fn with_subject(mut self, subject: impl Into<String>) -> Self {
        self.subject = Some(subject.into());
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SentReceipt {
    pub channel: ChannelKind,
    /// Message ts, email Message-ID, comment id.
    pub external_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    pub sent_at: DateTime<Utc>,
}

impl SentReceipt {
    pub fn new(channel: ChannelKind, external_id: impl Into<String>) -> Self {
        Self {
            channel,
            external_id: external_id.into(),
            url: None,
            sent_at: now(),
        }
    }
}

/// Slack, Teams, Email, JiraComment, PRComment.
///
/// `compose` produces drafts and never touches the network. `send` takes an [`ApprovedDraft`],
/// which only the send gate can create, so a channel cannot deliver anything a human (or an
/// explicit policy) has not released.
#[async_trait]
pub trait CommChannel: Send + Sync {
    fn kind(&self) -> ChannelKind;

    /// Format and validate. Override to convert Markdown to the channel's dialect or to check
    /// address syntax.
    fn compose(&self, message: OutboundMessage) -> Result<Draft> {
        Draft::from_message(self.kind(), message)
    }

    async fn send(&self, draft: &ApprovedDraft) -> Result<SentReceipt>;
}
