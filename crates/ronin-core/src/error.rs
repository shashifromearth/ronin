//! The one error type every Ronin crate returns.
//!
//! Providers must redact before building an error: messages end up in step records and logs.

use crate::budget::BudgetExceeded;
use crate::mode::{Capability, ModeKind};
use crate::report::Escalation;

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum RoninError {
    #[error("invalid input: {0}")]
    InvalidInput(String),

    #[error("{entity} not found: {id}")]
    NotFound { entity: &'static str, id: String },

    #[error("invalid {entity} transition: {from} -> {to}")]
    InvalidTransition {
        entity: &'static str,
        from: String,
        to: String,
    },

    /// The mode tried something outside its contract (see [`crate::mode`]).
    #[error("mode `{mode}` may not {capability}")]
    CapabilityDenied { mode: ModeKind, capability: Capability },

    /// The send gate refused to release a draft.
    #[error("send policy: {0}")]
    PolicyDenied(String),

    #[error("budget exceeded: {0}")]
    BudgetExceeded(BudgetExceeded),

    #[error("circuit `{name}` is open; retry in {retry_after_secs}s")]
    CircuitOpen { name: String, retry_after_secs: u64 },

    #[error("{provider}: {message}")]
    Provider {
        provider: String,
        message: String,
        status: Option<u16>,
        retryable: bool,
    },

    #[error("unsupported: {0}")]
    Unsupported(String),

    /// Ronin must stop and ask a human. Rendered as the one-line `BLOCKED · …` format.
    #[error("{0}")]
    Escalation(Box<Escalation>),

    #[error("configuration: {0}")]
    Config(String),

    #[error("audit chain broken at seq {seq}: {reason}")]
    AuditChain { seq: u64, reason: String },

    #[error("cancelled")]
    Cancelled,

    #[error(transparent)]
    Io(#[from] std::io::Error),

    #[error(transparent)]
    Json(#[from] serde_json::Error),

    #[error("{0}")]
    Other(String),
}

impl RoninError {
    pub fn invalid_input(message: impl Into<String>) -> Self {
        Self::InvalidInput(message.into())
    }

    pub fn not_found(entity: &'static str, id: impl ToString) -> Self {
        Self::NotFound {
            entity,
            id: id.to_string(),
        }
    }

    /// A provider error that retrying will not fix.
    pub fn provider(provider: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Provider {
            provider: provider.into(),
            message: message.into(),
            status: None,
            retryable: false,
        }
    }

    /// A provider error from an HTTP status; 429 and 5xx are retryable.
    pub fn provider_status(provider: impl Into<String>, status: u16, message: impl Into<String>) -> Self {
        Self::Provider {
            provider: provider.into(),
            message: message.into(),
            status: Some(status),
            retryable: status == 429 || status >= 500,
        }
    }

    pub fn escalation(escalation: Escalation) -> Self {
        Self::Escalation(Box::new(escalation))
    }

    pub fn is_retryable(&self) -> bool {
        matches!(self, Self::Provider { retryable: true, .. } | Self::Io(_))
    }

    /// True when the error says the provider itself is unhealthy, as opposed to "the thing you
    /// asked for does not exist". Only these count towards opening a circuit breaker.
    pub fn trips_breaker(&self) -> bool {
        self.is_retryable()
    }
}

pub type Result<T, E = RoninError> = std::result::Result<T, E>;
