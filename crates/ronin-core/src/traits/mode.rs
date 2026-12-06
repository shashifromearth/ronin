use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::Result;
use crate::context::RunContext;
use crate::mode::ModeKind;
use crate::report::{Escalation, StatusCard, TerminatorStatus};

/// What a mode hands back to the runner.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModeOutcome {
    pub status: TerminatorStatus,
    pub card: StatusCard,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub escalation: Option<Escalation>,
    /// Three sentences a future engineer must know. Persisted to memory after every run.
    pub lessons: String,
}

impl ModeOutcome {
    pub fn success(card: StatusCard, lessons: impl Into<String>) -> Self {
        Self {
            status: TerminatorStatus::Success,
            card,
            escalation: None,
            lessons: lessons.into(),
        }
    }

    pub fn blocked(escalation: Escalation, card: StatusCard) -> Self {
        let lessons = escalation.to_string();
        Self {
            status: TerminatorStatus::Blocked,
            card,
            escalation: Some(escalation),
            lessons,
        }
    }
}

/// One implementation per mode (Development, Analysis, Tester, BugFix, Review, Docs, Triage,
/// StatusReporter).
///
/// The runner owns the lifecycle: it moves the run through its states, persists the outcome and
/// lessons, and emits the terminator. A mode only does its work through `ctx`, which enforces the
/// mode contract, budgets, redaction and the send gate. Work inside `execute` should be wrapped in
/// `ctx.step(...)` so a resumed run replays finished steps instead of redoing them.
#[async_trait]
pub trait AgentMode: Send + Sync {
    fn kind(&self) -> ModeKind;

    /// Cheap checks before any tokens are spent (repo mapped, task shape). Return
    /// `RoninError::Escalation` to stop without starting.
    async fn preflight(&self, ctx: &RunContext) -> Result<()> {
        let _ = ctx;
        Ok(())
    }

    async fn execute(&self, ctx: &mut RunContext) -> Result<ModeOutcome>;
}
