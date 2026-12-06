//! Drafts: every outbound message Ronin produces, and its review lifecycle.
//!
//! ```text
//! Pending → Approved → Sent
//!    │         ├────→ Failed → (re-approve) Approved
//!    │         └────→ Pending   (edited: approval dropped)
//!    └────→ Rejected
//! ```

use std::fmt;
use std::str::FromStr;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::hashing::sha256_hex;
use crate::ids::{DraftId, RunId, TaskId};
use crate::policy::Approval;
use crate::time::now;
use crate::traits::comm::{OutboundMessage, SentReceipt};
use crate::{Result, RoninError};

str_enum! {
    pub enum ChannelKind {
        Slack => "slack",
        Teams => "teams",
        Email => "email",
        JiraComment => "jira_comment",
        PrComment => "pr_comment",
    }
}

str_enum! {
    pub enum DraftStatus {
        Pending => "pending",
        Approved => "approved",
        Rejected => "rejected",
        Sent => "sent",
        Failed => "failed",
    }
}

/// Where a draft would go: `slack:#eng`, `email:pm@example.com`, `jira_comment:PROJ-42`,
/// `pr_comment:acme/api#17`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DraftTarget {
    pub channel: ChannelKind,
    pub address: String,
}

impl DraftTarget {
    pub fn new(channel: ChannelKind, address: impl Into<String>) -> Self {
        Self {
            channel,
            address: address.into(),
        }
    }
}

impl fmt::Display for DraftTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.channel, self.address)
    }
}

impl FromStr for DraftTarget {
    type Err = RoninError;

    fn from_str(s: &str) -> Result<Self> {
        let (channel, address) = s
            .split_once(':')
            .filter(|(_, a)| !a.trim().is_empty())
            .ok_or_else(|| RoninError::invalid_input(format!("expected <channel>:<address>, got `{s}`")))?;
        Ok(Self::new(channel.parse()?, address.trim()))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rejection {
    pub by: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Draft {
    pub id: DraftId,
    pub target: DraftTarget,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    pub body: String,
    pub status: DraftStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<RunId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<TaskId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval: Option<Approval>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rejection: Option<Rejection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<SentReceipt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl Draft {
    pub fn new(target: DraftTarget, subject: Option<String>, body: impl Into<String>) -> Self {
        let at = now();
        Self {
            id: DraftId::new(),
            target,
            subject,
            body: body.into(),
            status: DraftStatus::Pending,
            run_id: None,
            task_id: None,
            approval: None,
            rejection: None,
            receipt: None,
            error: None,
            created_at: at,
            updated_at: at,
        }
    }

    pub fn from_message(channel: ChannelKind, message: OutboundMessage) -> Result<Self> {
        if message.address.trim().is_empty() {
            return Err(RoninError::invalid_input(format!("{channel} draft needs an address")));
        }
        if message.body.trim().is_empty() {
            return Err(RoninError::invalid_input(format!("{channel} draft needs a body")));
        }
        let mut draft = Self::new(
            DraftTarget::new(channel, message.address.trim()),
            message.subject,
            message.body,
        );
        draft.run_id = message.run_id;
        draft.task_id = message.task_id;
        Ok(draft)
    }

    /// Hash of exactly what would be sent. An approval records it, and the send gate refuses to
    /// release a draft whose content no longer matches what was approved.
    pub fn fingerprint(&self) -> String {
        sha256_hex(format!("{}\u{1f}{:?}\u{1f}{}", self.target, self.subject, self.body))
    }

    fn move_to(&mut self, to: DraftStatus) -> Result<()> {
        use DraftStatus::*;
        let allowed = matches!(
            (self.status, to),
            (Pending, Approved | Rejected)
                | (Approved, Sent | Failed | Rejected | Pending)
                | (Failed, Approved | Rejected | Pending)
        );
        if !allowed {
            return Err(RoninError::InvalidTransition {
                entity: "draft",
                from: self.status.to_string(),
                to: to.to_string(),
            });
        }
        self.status = to;
        self.updated_at = now();
        Ok(())
    }

    pub fn approve(&mut self, mut approval: Approval) -> Result<()> {
        self.move_to(DraftStatus::Approved)?;
        approval.fingerprint = Some(self.fingerprint());
        self.approval = Some(approval);
        self.error = None;
        Ok(())
    }

    pub fn reject(&mut self, by: impl Into<String>, note: Option<String>) -> Result<()> {
        self.move_to(DraftStatus::Rejected)?;
        self.approval = None;
        self.rejection = Some(Rejection {
            by: by.into(),
            note,
            at: now(),
        });
        Ok(())
    }

    /// Changes content. Any approval is dropped: the new text has not been reviewed.
    pub fn edit(&mut self, subject: Option<String>, body: impl Into<String>) -> Result<()> {
        if self.status != DraftStatus::Pending {
            self.move_to(DraftStatus::Pending)?;
        }
        self.subject = subject;
        self.body = body.into();
        self.approval = None;
        self.updated_at = now();
        Ok(())
    }

    pub fn mark_sent(&mut self, receipt: SentReceipt) -> Result<()> {
        self.move_to(DraftStatus::Sent)?;
        self.receipt = Some(receipt);
        Ok(())
    }

    /// A failed send needs a fresh approval before it is retried.
    pub fn mark_failed(&mut self, error: impl Into<String>) -> Result<()> {
        self.move_to(DraftStatus::Failed)?;
        self.approval = None;
        self.error = Some(error.into());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draft() -> Draft {
        Draft::new(
            DraftTarget::new(ChannelKind::Slack, "#eng"),
            None,
            "PROJ-42 is in review",
        )
    }

    #[test]
    fn lifecycle() {
        let mut d = draft();
        assert!(
            d.mark_sent(SentReceipt::new(ChannelKind::Slack, "1")).is_err(),
            "cannot send unapproved"
        );
        d.approve(Approval::human("alice", None)).unwrap();
        assert_eq!(
            d.approval.as_ref().unwrap().fingerprint.as_deref(),
            Some(d.fingerprint().as_str())
        );
        d.mark_failed("timeout").unwrap();
        assert!(d.approval.is_none());
        d.approve(Approval::human("alice", None)).unwrap();
        d.mark_sent(SentReceipt::new(ChannelKind::Slack, "1")).unwrap();
        assert!(d.edit(None, "changed").is_err(), "sent drafts are final");
    }

    #[test]
    fn editing_drops_approval() {
        let mut d = draft();
        d.approve(Approval::human("alice", None)).unwrap();
        d.edit(None, "PROJ-42 is merged").unwrap();
        assert_eq!(d.status, DraftStatus::Pending);
        assert!(d.approval.is_none());
    }

    #[test]
    fn parses_targets() {
        let t: DraftTarget = "pr_comment:acme/api#17".parse().unwrap();
        assert_eq!(t, DraftTarget::new(ChannelKind::PrComment, "acme/api#17"));
        assert!("slack:".parse::<DraftTarget>().is_err());
        assert!("carrier-pigeon:x".parse::<DraftTarget>().is_err());
    }
}
