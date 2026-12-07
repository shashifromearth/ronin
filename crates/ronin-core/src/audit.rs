//! Append-only, hash-chained audit log entries.
//!
//! Each sealed entry commits to its sequence number, the previous entry's hash and its own
//! canonical content. Editing, deleting or reordering any entry breaks every hash after it, which
//! [`verify_chain`] reports. Storage backends only ever append (see `traits::store::AuditLog`).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::hashing::{canonical_json, sha256_hex};
use crate::ids::{AuditId, RunId, TaskId};
use crate::time::now;
use crate::{Result, RoninError};

/// `prev_hash` of the first entry.
pub const GENESIS_HASH: &str = concat!(
    "00000000", "00000000", "00000000", "00000000", "00000000", "00000000", "00000000", "00000000"
);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Actor {
    Ronin { run_id: Option<RunId> },
    Human { id: String },
    System,
}

str_enum! {
    pub enum AuditAction {
        TaskPulled => "task_pulled",
        RunQueued => "run_queued",
        /// A queued run's start time changed: planned for later, or told to start now.
        RunPlanned => "run_planned",
        RunTransition => "run_transition",
        StepFailed => "step_failed",
        ArtifactCreated => "artifact_created",
        CommitCreated => "commit_created",
        BranchPushed => "branch_pushed",
        PrOpened => "pr_opened",
        PrMarkedReady => "pr_marked_ready",
        /// The PR changed after Ronin opened it: CI result, review, merged or closed.
        PrUpdated => "pr_updated",
        DraftCreated => "draft_created",
        DraftHeld => "draft_held",
        DraftApproved => "draft_approved",
        DraftRejected => "draft_rejected",
        DraftSent => "draft_sent",
        DraftFailed => "draft_failed",
        PolicyDenied => "policy_denied",
        BudgetExceeded => "budget_exceeded",
        CircuitOpened => "circuit_opened",
        Escalated => "escalated",
        SensitiveOverride => "sensitive_override",
        SecretRedacted => "secret_redacted",
        ConfigLoaded => "config_loaded",
        FileWritten => "file_written",
        CommandRun => "command_run",
        AgentRun => "agent_run",
        /// A label or comment on the code host started a run (subject: the event id).
        TriggerReceived => "trigger_received",
        /// A label or comment asked for a run and was not acted on: who asked is not allowed, an
        /// unknown command, a limit (subject: the event id).
        TriggerRefused => "trigger_refused",
        /// Autopilot was turned on or off, changed, or paused itself (subject: on, off, paused).
        AutopilotChanged => "autopilot_changed",
        /// Autopilot queued a task (subject: the task key).
        AutopilotPicked => "autopilot_picked",
        /// Autopilot passed a task over, and why (subject: the task key).
        AutopilotSkipped => "autopilot_skipped",
        /// Ronin was put to sleep (nothing starts until it wakes) or woke up (subject: asleep, awake).
        SleepChanged => "sleep_changed",
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AuditEntry {
    pub at: DateTime<Utc>,
    pub actor: Actor,
    pub action: AuditAction,
    /// What the action was about: a draft target, a branch, a state change.
    pub subject: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<RunId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<TaskId>,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub details: Value,
}

impl AuditEntry {
    pub fn new(actor: Actor, action: AuditAction, subject: impl Into<String>) -> Self {
        Self {
            at: now(),
            actor,
            action,
            subject: subject.into(),
            run_id: None,
            task_id: None,
            details: Value::Null,
        }
    }

    #[must_use]
    pub fn with_run(mut self, run_id: RunId) -> Self {
        self.run_id = Some(run_id);
        self
    }

    #[must_use]
    pub fn with_task(mut self, task_id: TaskId) -> Self {
        self.task_id = Some(task_id);
        self
    }

    #[must_use]
    pub fn with_details(mut self, details: Value) -> Self {
        self.details = details;
        self
    }

    /// Binds the entry into the chain. Called by the store while it holds its append lock.
    pub fn seal(self, seq: u64, prev_hash: &str) -> Result<SealedAuditEntry> {
        let hash = entry_hash(seq, prev_hash, &self)?;
        Ok(SealedAuditEntry {
            id: AuditId::new(),
            seq,
            entry: self,
            prev_hash: prev_hash.to_string(),
            hash,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SealedAuditEntry {
    pub id: AuditId,
    /// 1-based and gapless.
    pub seq: u64,
    pub entry: AuditEntry,
    pub prev_hash: String,
    pub hash: String,
}

impl SealedAuditEntry {
    pub fn verify(&self) -> Result<bool> {
        Ok(entry_hash(self.seq, &self.prev_hash, &self.entry)? == self.hash)
    }
}

fn entry_hash(seq: u64, prev_hash: &str, entry: &AuditEntry) -> Result<String> {
    Ok(sha256_hex(format!(
        "{seq}\u{1f}{prev_hash}\u{1f}{}",
        canonical_json(entry)?
    )))
}

/// Checks a contiguous slice of the chain. `anchor` is the `(seq, hash)` of the entry just
/// before the slice, or `None` when the slice starts at the beginning of the log.
pub fn verify_chain(entries: &[SealedAuditEntry], anchor: Option<(u64, &str)>) -> Result<()> {
    let (mut prev_seq, mut prev_hash) = anchor.map_or((0, GENESIS_HASH.to_string()), |(s, h)| (s, h.to_string()));
    for e in entries {
        let broken = |reason: &str| RoninError::AuditChain {
            seq: e.seq,
            reason: reason.to_string(),
        };
        if e.seq != prev_seq + 1 {
            return Err(broken(&format!("expected seq {}", prev_seq + 1)));
        }
        if e.prev_hash != prev_hash {
            return Err(broken("prev_hash does not match the previous entry"));
        }
        if !e.verify()? {
            return Err(broken("content does not match its hash"));
        }
        prev_seq = e.seq;
        prev_hash.clone_from(&e.hash);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn chain(n: u64) -> Vec<SealedAuditEntry> {
        let mut out: Vec<SealedAuditEntry> = Vec::new();
        for seq in 1..=n {
            let prev = out.last().map_or(GENESIS_HASH.to_string(), |e| e.hash.clone());
            let entry = AuditEntry::new(Actor::System, AuditAction::DraftCreated, format!("slack:#eng-{seq}"))
                .with_details(json!({"n": seq}));
            out.push(entry.seal(seq, &prev).unwrap());
        }
        out
    }

    #[test]
    fn intact_chain_verifies() {
        verify_chain(&chain(5), None).unwrap();
    }

    #[test]
    fn tampering_is_detected() {
        let mut c = chain(5);
        c[2].entry.subject = "slack:#elsewhere".into();
        assert!(matches!(
            verify_chain(&c, None),
            Err(RoninError::AuditChain { seq: 3, .. })
        ));

        let mut c = chain(5);
        c.remove(1);
        assert!(matches!(
            verify_chain(&c, None),
            Err(RoninError::AuditChain { seq: 3, .. })
        ));
    }

    #[test]
    fn survives_a_json_round_trip() {
        let c = chain(3);
        let back: Vec<SealedAuditEntry> = serde_json::from_str(&serde_json::to_string(&c).unwrap()).unwrap();
        verify_chain(&back, None).unwrap();
    }

    #[test]
    fn verifies_from_an_anchor() {
        let c = chain(4);
        verify_chain(&c[2..], Some((2, &c[1].hash))).unwrap();
    }
}
