//! External coding agents behind `ronin_core::traits::agent::CodingAgent`.
//!
//! Shipped: [`ClaudeCodeAgent`] (`claude -p`), [`CodexAgent`] (`codex exec`), [`GeminiAgent`]
//! (`gemini -p`), [`CopilotAgent`] (`copilot -p`) and [`AiderAgent`] (`aider --message-file`),
//! each driven headless in a task worktree with the tightest permissions its CLI offers. Ronin
//! keeps the parts that make a change trustworthy: the agent gets a scrubbed environment and no
//! Ronin credentials, and Ronin itself verifies the result, checks the diff against the mode
//! contract, commits and opens the draft PR.

pub mod aider;
pub mod claude_code;
pub mod codex;
mod common;
pub mod copilot;
pub mod gemini;

pub use aider::{AiderAgent, AiderConfig, AiderKey};
pub use claude_code::{ClaudeAuth, ClaudeCodeAgent, ClaudeCodeConfig, SandboxMode};
pub use codex::{CodexAgent, CodexAuth, CodexConfig};
pub use common::Pricing;
pub use copilot::{CopilotAgent, CopilotAuth, CopilotConfig};
pub use gemini::{GeminiAgent, GeminiAuth, GeminiConfig};
