//! The send gate. Nothing leaves the machine unless this module says so.
//!
//! [`CommChannel::send`](crate::traits::comm::CommChannel::send) only accepts an
//! [`ApprovedDraft`], whose fields are private and which only [`SendGate`] can build. So a channel
//! implementation in another crate cannot send a draft that has not passed the gate, however it
//! is called.
//!
//! * `draft_only` (default): a human approves every draft.
//! * `allow_list`: drafts to listed targets go out automatically; the rest wait for a human.
//! * `autonomous`: everything goes out automatically. Still audited and budgeted.
//!
//! A human approval is valid under every policy. A policy approval is re-checked at release time,
//! so tightening the policy stops drafts that were approved under the old one.

use std::fmt;
use std::str::FromStr;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::draft::{ChannelKind, Draft, DraftStatus, DraftTarget};
use crate::time::now;
use crate::{Result, RoninError};

str_enum! {
    #[derive(Default)]
    pub enum SendPolicy {
        #[default]
        DraftOnly => "draft_only",
        AllowList => "allow_list",
        Autonomous => "autonomous",
    }
}

/// `slack:#ronin-*` style rule. A trailing `*` matches any address with that prefix; anything
/// else must match exactly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AllowRule {
    pub channel: ChannelKind,
    pub address: String,
}

impl AllowRule {
    pub fn matches(&self, target: &DraftTarget) -> bool {
        if self.channel != target.channel {
            return false;
        }
        match self.address.strip_suffix('*') {
            Some(prefix) => target.address.starts_with(prefix),
            None => target.address == self.address,
        }
    }
}

impl fmt::Display for AllowRule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.channel, self.address)
    }
}

impl FromStr for AllowRule {
    type Err = RoninError;

    fn from_str(s: &str) -> Result<Self> {
        let target: DraftTarget = s.parse()?;
        Ok(Self {
            channel: target.channel,
            address: target.address,
        })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendPolicyConfig {
    #[serde(default)]
    pub mode: SendPolicy,
    #[serde(default)]
    pub allow_list: Vec<AllowRule>,
}

impl SendPolicyConfig {
    pub fn new(mode: SendPolicy) -> Self {
        Self {
            mode,
            allow_list: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Principal {
    Human { id: String },
    Policy { rule: String },
}

impl fmt::Display for Principal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Human { id } => write!(f, "human:{id}"),
            Self::Policy { rule } => write!(f, "policy:{rule}"),
        }
    }
}

/// Who said yes, and to exactly what content (`fingerprint`, filled in by `Draft::approve`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Approval {
    pub principal: Principal,
    pub at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
}

impl Approval {
    pub fn human(id: impl Into<String>, note: Option<String>) -> Self {
        Self {
            principal: Principal::Human { id: id.into() },
            at: now(),
            note,
            fingerprint: None,
        }
    }

    pub fn policy(rule: impl Into<String>) -> Self {
        Self {
            principal: Principal::Policy { rule: rule.into() },
            at: now(),
            note: None,
            fingerprint: None,
        }
    }

    pub fn is_human(&self) -> bool {
        matches!(self.principal, Principal::Human { .. })
    }
}

/// Proof that a draft passed the gate. Cannot be constructed outside this crate.
#[derive(Debug, Clone)]
pub struct ApprovedDraft {
    draft: Draft,
    approval: Approval,
}

impl ApprovedDraft {
    pub fn draft(&self) -> &Draft {
        &self.draft
    }

    pub fn approval(&self) -> &Approval {
        &self.approval
    }
}

#[derive(Debug)]
pub enum GateDecision {
    Send(Box<ApprovedDraft>),
    Hold { reason: String },
}

#[derive(Debug, Clone, Default)]
pub struct SendGate {
    config: SendPolicyConfig,
}

impl SendGate {
    pub fn new(config: SendPolicyConfig) -> Self {
        Self { config }
    }

    pub fn config(&self) -> &SendPolicyConfig {
        &self.config
    }

    /// The rule, if any, that lets this target go out without a human.
    pub fn automatic_rule(&self, target: &DraftTarget) -> Option<String> {
        match self.config.mode {
            SendPolicy::DraftOnly => None,
            SendPolicy::AllowList => self
                .config
                .allow_list
                .iter()
                .find(|r| r.matches(target))
                .map(|r| format!("allow_list:{r}")),
            SendPolicy::Autonomous => Some("autonomous".to_string()),
        }
    }

    /// The automatic path, used by the runtime right after a draft is created. Approves the
    /// draft in place when the policy allows it to go out without a human.
    pub fn evaluate(&self, draft: &mut Draft) -> GateDecision {
        if draft.status != DraftStatus::Pending {
            return GateDecision::Hold {
                reason: format!("draft is {}", draft.status),
            };
        }
        let Some(rule) = self.automatic_rule(&draft.target) else {
            let reason = match self.config.mode {
                SendPolicy::DraftOnly => "send_policy=draft_only: waiting for human approval".to_string(),
                _ => format!("{} is not on the allow list: waiting for human approval", draft.target),
            };
            return GateDecision::Hold { reason };
        };
        if let Err(e) = draft.approve(Approval::policy(rule)) {
            return GateDecision::Hold { reason: e.to_string() };
        }
        match self.release(draft) {
            Ok(approved) => GateDecision::Send(Box::new(approved)),
            Err(e) => GateDecision::Hold { reason: e.to_string() },
        }
    }

    /// The only way to obtain an [`ApprovedDraft`].
    pub fn release(&self, draft: &Draft) -> Result<ApprovedDraft> {
        if draft.status != DraftStatus::Approved {
            return Err(RoninError::PolicyDenied(format!(
                "draft {} is {}, not approved",
                draft.id, draft.status
            )));
        }
        let approval = draft
            .approval
            .as_ref()
            .ok_or_else(|| RoninError::PolicyDenied(format!("draft {} has no approval record", draft.id)))?;
        if approval.fingerprint.as_deref() != Some(draft.fingerprint().as_str()) {
            return Err(RoninError::PolicyDenied(format!(
                "draft {} changed after it was approved; approve it again",
                draft.id
            )));
        }
        if let Principal::Policy { rule } = &approval.principal
            && self.automatic_rule(&draft.target).is_none()
        {
            return Err(RoninError::PolicyDenied(format!(
                "draft {} was approved by `{rule}`, which send_policy={} no longer allows",
                draft.id, self.config.mode
            )));
        }
        Ok(ApprovedDraft {
            draft: draft.clone(),
            approval: approval.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draft(channel: ChannelKind, address: &str) -> Draft {
        Draft::new(DraftTarget::new(channel, address), None, "PROJ-42: PR #17 is green")
    }

    #[test]
    fn draft_only_holds_everything() {
        let gate = SendGate::default();
        let mut d = draft(ChannelKind::Slack, "#eng");
        assert!(matches!(gate.evaluate(&mut d), GateDecision::Hold { .. }));
        assert_eq!(d.status, DraftStatus::Pending);
        assert!(gate.release(&d).is_err());
    }

    #[test]
    fn human_approval_works_under_draft_only() {
        let gate = SendGate::default();
        let mut d = draft(ChannelKind::Slack, "#eng");
        d.approve(Approval::human("alice", Some("lgtm".into()))).unwrap();
        let approved = gate.release(&d).unwrap();
        assert!(approved.approval().is_human());
    }

    #[test]
    fn allow_list_matches_exact_and_prefix() {
        let gate = SendGate::new(SendPolicyConfig {
            mode: SendPolicy::AllowList,
            allow_list: vec![
                "slack:#ronin-*".parse().unwrap(),
                "email:lead@example.com".parse().unwrap(),
            ],
        });
        let mut ok = draft(ChannelKind::Slack, "#ronin-status");
        assert!(matches!(gate.evaluate(&mut ok), GateDecision::Send(_)));
        let mut ok = draft(ChannelKind::Email, "lead@example.com");
        assert!(matches!(gate.evaluate(&mut ok), GateDecision::Send(_)));
        let mut held = draft(ChannelKind::Slack, "#general");
        assert!(matches!(gate.evaluate(&mut held), GateDecision::Hold { .. }));
        let mut held = draft(ChannelKind::Teams, "#ronin-status");
        assert!(matches!(gate.evaluate(&mut held), GateDecision::Hold { .. }));
    }

    #[test]
    fn content_change_after_approval_is_refused() {
        let gate = SendGate::default();
        let mut d = draft(ChannelKind::Slack, "#eng");
        d.approve(Approval::human("alice", None)).unwrap();
        d.body.push_str(" (and also deploy prod)");
        let err = gate.release(&d).unwrap_err();
        assert!(err.to_string().contains("changed after it was approved"), "{err}");
    }

    #[test]
    fn tightening_policy_stops_policy_approved_drafts() {
        let loose = SendGate::new(SendPolicyConfig::new(SendPolicy::Autonomous));
        let mut d = draft(ChannelKind::Slack, "#eng");
        assert!(matches!(loose.evaluate(&mut d), GateDecision::Send(_)));
        let strict = SendGate::default();
        assert!(strict.release(&d).is_err());
    }
}
