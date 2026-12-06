//! Ronin's agent modes, one `AgentMode` per mode contract row in System.md.
//!
//! A mode reaches the world only through `RunContext`, which enforces the contract (capabilities
//! per mode and per changed file), budgets, breakers, redaction and the send gate.
//!
//! All eight are built: [`DevelopmentMode`] (which also runs BugFix, Tester and Docs under their
//! own contracts), [`AnalysisMode`], [`ReviewMode`], [`TriageMode`] and [`StatusReporterMode`].

pub mod analysis;
pub mod development;
pub mod instructions;
pub mod review;
pub mod status;
pub mod triage;
mod util;

use std::sync::Arc;

use ronin_core::mode::ModeKind;
use ronin_core::traits::mode::AgentMode;

pub use analysis::{AnalysisConfig, AnalysisMode};
pub use development::{DevelopmentConfig, DevelopmentMode, ProjectCommands};
pub use review::{ReviewConfig, ReviewMode};
pub use status::StatusReporterMode;
pub use triage::{Route, TriageConfig, TriageMode};

/// The implementation for `kind`, with default configuration. Every mode is built.
pub fn mode_for(kind: ModeKind) -> Option<Arc<dyn AgentMode>> {
    Some(match kind {
        ModeKind::StatusReporter => Arc::new(StatusReporterMode::new()),
        ModeKind::Development => Arc::new(DevelopmentMode::new()),
        ModeKind::BugFix => Arc::new(DevelopmentMode::bug_fix()),
        ModeKind::Tester => Arc::new(DevelopmentMode::tester()),
        ModeKind::Docs => Arc::new(DevelopmentMode::docs()),
        ModeKind::Analysis => Arc::new(AnalysisMode::new()),
        ModeKind::Review => Arc::new(ReviewMode::new()),
        ModeKind::Triage => Arc::new(TriageMode::new()),
    })
}
