//! Shared types, traits and safety rails for Ronin.
//!
//! Every other Ronin crate depends on this one, and it depends on none of them. Rules that must
//! hold no matter which provider or mode is plugged in live here so they cannot be skipped:
//!
//! * the send gate ([`policy::SendGate`]): a [`traits::comm::CommChannel`] can only send an
//!   [`policy::ApprovedDraft`], and only this crate can build one;
//! * the mode contract ([`mode::Capability`]), enforced per call and per changed file;
//! * escalation rules for sensitive or wide changes ([`safety::ChangeRisk`]);
//! * token/cost budgets ([`budget`]) and circuit breakers ([`circuit`]);
//! * the hash-chained, append-only audit log ([`audit`]);
//! * secret handling and redaction ([`secret`]);
//! * worktree file and process access: contained paths, read-before-write, a command policy
//!   and a scrubbed environment ([`workspace`]).
//!
//! Modes reach providers only through [`context::RunContext`], which applies all of the above.

#[macro_use]
mod macros;

pub mod artifact;
pub mod audit;
pub mod budget;
pub mod circuit;
pub mod context;
pub mod draft;
pub mod error;
pub mod events;
pub mod hashing;
pub mod ids;
pub mod job;
pub mod memory;
pub mod mode;
pub mod policy;
pub mod repo;
pub mod report;
pub mod run;
pub mod safety;
pub mod secret;
pub mod task;
pub mod time;
pub mod timeline;
pub mod timeline_text;
pub mod traits;
pub mod workspace;

#[cfg(any(test, feature = "mock"))]
pub mod mock;

pub use error::{Result, RoninError};

/// The types most crates need, in one import.
pub mod prelude {
    pub use crate::artifact::{Artifact, ArtifactContent, ArtifactKind};
    pub use crate::audit::{Actor, AuditAction, AuditEntry, SealedAuditEntry};
    pub use crate::budget::{Budget, BudgetExceeded, BudgetLimit, Usage, Usd};
    pub use crate::circuit::{CircuitBreaker, CircuitBreakerConfig, CircuitState};
    pub use crate::context::{CancelHandle, RunContext, Services, StepStart, StepTicket};
    pub use crate::draft::{ChannelKind, Draft, DraftStatus, DraftTarget};
    pub use crate::ids::{ArtifactId, AuditId, DraftId, MemoryId, RunId, StepId, TaskId};
    pub use crate::memory::{MemoryKind, MemoryMetadata, MemoryRecord, MetadataFilter, RecallHit, RecallQuery};
    pub use crate::mode::{Capability, ModeKind};
    pub use crate::policy::{
        AllowRule, Approval, ApprovedDraft, GateDecision, Principal, SendGate, SendPolicy, SendPolicyConfig,
    };
    pub use crate::repo::{RepoKey, RepoRef, ScmKind};
    pub use crate::report::{Escalation, EscalationTrigger, RunTerminator, StatusCard, TerminatorStatus};
    pub use crate::run::{Checkpoint, IdempotencyKey, Run, RunState, Step, StepStatus};
    pub use crate::secret::{Redactor, Secret, SecretStore};
    pub use crate::task::{ExternalRef, Priority, Task, TaskKind, TaskQuery, TaskStatus, TrackerKind};
    pub use crate::traits::comm::{CommChannel, OutboundMessage, SentReceipt};
    pub use crate::traits::llm::{
        ChatMessage, ChatRequest, ChatResponse, LlmKind, LlmProvider, ModelPricing, Role, TokenUsage,
    };
    pub use crate::traits::memory::{Memory, ScoredRecord, VectorStore};
    pub use crate::traits::mode::{AgentMode, ModeOutcome};
    pub use crate::traits::scm::{
        CommitId, CommitSpec, CommitType, ConventionalCommit, DiffStat, PrBody, PrRequest, PrState, PullRequest,
        ScmProvider, Worktree,
    };
    pub use crate::traits::store::{ArtifactStore, AuditLog, DraftStore, NoSqlStore, RunStore, TaskStore};
    pub use crate::traits::tracker::IssueTracker;
    pub use crate::traits::workspace::{CommandOutput, CommandSpec, SearchHit, Workspace};
    pub use crate::workspace::{LocalWorkspace, RelPath};
    pub use crate::{Result, RoninError};
}

/// Locks a mutex, recovering the data if another thread panicked while holding it: a poisoned
/// counter or queue is still the best state we have, and refusing to proceed would wedge a run.
pub(crate) fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}
